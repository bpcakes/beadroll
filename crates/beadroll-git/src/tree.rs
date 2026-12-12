use crate::hash::object_id;
use crate::{ObjectFormat, ObjectKind, Oid};

pub fn blob_tree_id(entries: &[(&str, &Oid)], format: ObjectFormat) -> Option<Oid> {
    let mut data = Vec::new();
    let mut previous = None;
    for &(name, oid) in entries {
        if name.is_empty()
            || name.contains(['\0', '\n', '\r', '\t', '/', '"'])
            || previous.is_some_and(|before| before >= name)
            || oid.format() != format
        {
            return None;
        }
        data.extend_from_slice(b"100644 ");
        data.extend_from_slice(name.as_bytes());
        data.push(0);
        data.extend(oid.raw_bytes());
        previous = Some(name);
    }
    Some(object_id(ObjectKind::Tree, &data, format))
}

#[cfg(test)]
mod tests {
    use super::{ObjectFormat, Oid, blob_tree_id};

    #[test]
    fn ordinary_tree_names_match_mktree_in_both_object_formats() {
        for format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
            let (_dir, env) = crate::testing::bare(format.as_str());
            let blob = env
                .git(["hash-object", "-w", "--stdin"])
                .input(b"contents".to_vec())
                .string()
                .unwrap();
            let blob = Oid::parse(&blob).unwrap();
            let other = match format {
                ObjectFormat::Sha1 => ObjectFormat::Sha256,
                ObjectFormat::Sha256 => ObjectFormat::Sha1,
            };
            assert!(blob_tree_id(&[("a", &blob)], other).is_none());
            for names in [vec![], vec!["a.json", "a.jsonl", "z.json", "é.json"]] {
                let entries: Vec<(&str, &Oid)> = names.iter().map(|name| (*name, &blob)).collect();
                let input: String = entries
                    .iter()
                    .map(|(name, oid)| format!("100644 blob {oid}\t{name}\n"))
                    .collect();
                let tree = env
                    .git(["mktree"])
                    .input(input.into_bytes())
                    .string()
                    .unwrap();
                assert_eq!(blob_tree_id(&entries, format), Oid::parse(&tree));
            }
            for name in ["", "\"quoted\"", "a/b", "a\nb", "a\tb", "a\0b"] {
                assert!(blob_tree_id(&[(name, &blob)], format).is_none());
            }
            assert!(blob_tree_id(&[("b", &blob), ("a", &blob)], format).is_none());
            assert!(blob_tree_id(&[("a", &blob), ("a", &blob)], format).is_none());
        }
    }
}
