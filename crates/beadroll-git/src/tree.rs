use crate::hash::object_id;
use crate::{ObjectFormat, ObjectKind};

pub fn blob_tree_id(entries: &[(&str, &str)], format: ObjectFormat) -> Option<String> {
    let mut data = Vec::new();
    let mut previous = None;
    for &(name, oid) in entries {
        if name.is_empty()
            || name.contains(['\0', '\n', '\r', '\t', '/', '"'])
            || previous.is_some_and(|before| before >= name)
            || oid.len() != format.hex_len()
        {
            return None;
        }
        data.extend_from_slice(b"100644 ");
        data.extend_from_slice(name.as_bytes());
        data.push(0);
        let digit = |b: u8| match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            _ => None,
        };
        for pair in oid.as_bytes().as_chunks::<2>().0 {
            data.push(digit(pair[0])? * 16 + digit(pair[1])?);
        }
        previous = Some(name);
    }
    Some(object_id(ObjectKind::Tree, &data, format))
}

#[cfg(test)]
mod tests {
    use super::{ObjectFormat, blob_tree_id};

    #[test]
    fn ordinary_tree_names_match_mktree_in_both_object_formats() {
        for format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
            let (_dir, env) = crate::testing::bare(format.as_str());
            let blob = env
                .git(["hash-object", "-w", "--stdin"])
                .input(b"contents".to_vec())
                .string()
                .unwrap();
            for names in [vec![], vec!["a.json", "a.jsonl", "z.json", "é.json"]] {
                let entries: Vec<(&str, &str)> =
                    names.iter().map(|name| (*name, blob.as_str())).collect();
                let input: String = entries
                    .iter()
                    .map(|(name, oid)| format!("100644 blob {oid}\t{name}\n"))
                    .collect();
                let tree = env
                    .git(["mktree"])
                    .input(input.into_bytes())
                    .string()
                    .unwrap();
                assert_eq!(blob_tree_id(&entries, format), Some(tree));
            }
            for name in ["", "\"quoted\"", "a/b", "a\nb", "a\tb", "a\0b"] {
                assert!(blob_tree_id(&[(name, &blob)], format).is_none());
            }
            assert!(blob_tree_id(&[("b", &blob), ("a", &blob)], format).is_none());
            assert!(blob_tree_id(&[("a", &blob), ("a", &blob)], format).is_none());
        }
    }
}
