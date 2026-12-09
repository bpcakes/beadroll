use std::collections::HashSet;

use super::super::codec::{Reader, Unreadable, Writer};
use crate::json::Value;
use crate::state::Dangling;
use crate::state::dangling::Member;

const DEPENDS_ON_ID: u8 = 0;
const TYPE: u8 = 1;
const CREATED_AT: u8 = 2;
const CREATED_BY: u8 = 3;
const METADATA: u8 = 4;
const THREAD_ID: u8 = 5;
const EXTRA: u8 = 6;

const RESERVED: [&str; 6] = [
    "depends_on_id",
    "type",
    "created_at",
    "created_by",
    "metadata",
    "thread_id",
];

pub(super) fn write_dangling(w: &mut Writer, entries: &[Dangling]) {
    w.count(entries.len());
    for dep in entries {
        w.count(dep.order.len());
        for member in &dep.order {
            match member {
                Member::DependsOnId => {
                    w.byte(DEPENDS_ON_ID);
                    w.text(&dep.depends_on_id);
                }
                Member::Type(raw) => {
                    w.byte(TYPE);
                    w.value(raw);
                }
                Member::CreatedAt => {
                    w.byte(CREATED_AT);
                    w.value(dep.created_at.as_ref().unwrap_or(&Value::Null));
                }
                Member::CreatedBy => {
                    w.byte(CREATED_BY);
                    w.value(dep.created_by.as_ref().unwrap_or(&Value::Null));
                }
                Member::Metadata => {
                    w.byte(METADATA);
                    w.value(dep.metadata.as_ref().unwrap_or(&Value::Null));
                }
                Member::ThreadId => {
                    w.byte(THREAD_ID);
                    w.value(dep.thread_id.as_ref().unwrap_or(&Value::Null));
                }
                Member::Extra(name, value) => {
                    w.byte(EXTRA);
                    w.text(name);
                    w.value(value);
                }
            }
        }
    }
}

pub(super) fn read_dangling(r: &mut Reader<'_>) -> Result<Vec<Dangling>, Unreadable> {
    let n = r.count()?;
    let mut entries = Vec::with_capacity(n);
    for _ in 0..n {
        entries.push(read_one(r)?);
    }
    Ok(entries)
}

const BAD: Unreadable = Unreadable("a dangling dependency");

fn claim_known(seen_known: &mut u8, tag: u8) -> Result<(), Unreadable> {
    let bit = 1_u8 << tag;
    if *seen_known & bit != 0 {
        return Err(BAD);
    }
    *seen_known |= bit;
    Ok(())
}

fn read_one(r: &mut Reader<'_>) -> Result<Dangling, Unreadable> {
    let count = r.count()?;
    let mut seen_known: u8 = 0;
    let mut seen_extra = HashSet::new();
    let mut depends_on_id = None;
    let mut kind = None;
    let mut created_at = None;
    let mut created_by = None;
    let mut metadata = None;
    let mut thread_id = None;
    let mut order = Vec::with_capacity(count);
    for _ in 0..count {
        let tag = r.byte()?;
        let member = match tag {
            DEPENDS_ON_ID => {
                claim_known(&mut seen_known, tag)?;
                let target = r.text()?;
                if target.is_empty() {
                    return Err(BAD);
                }
                depends_on_id = Some(target);
                Member::DependsOnId
            }
            TYPE => {
                claim_known(&mut seen_known, tag)?;
                match r.value()? {
                    Value::Null => Member::Type(Value::Null),
                    Value::Str(raw) => {
                        if !raw.is_empty() {
                            kind = Some(raw.clone());
                        }
                        Member::Type(Value::Str(raw))
                    }
                    _ => return Err(BAD),
                }
            }
            CREATED_AT => {
                claim_known(&mut seen_known, tag)?;
                created_at = Some(r.value()?);
                Member::CreatedAt
            }
            CREATED_BY => {
                claim_known(&mut seen_known, tag)?;
                created_by = Some(r.value()?);
                Member::CreatedBy
            }
            METADATA => {
                claim_known(&mut seen_known, tag)?;
                metadata = Some(r.value()?);
                Member::Metadata
            }
            THREAD_ID => {
                claim_known(&mut seen_known, tag)?;
                thread_id = Some(r.value()?);
                Member::ThreadId
            }
            EXTRA => {
                let name = r.text()?;
                if RESERVED.contains(&name.as_str()) || !seen_extra.insert(name.clone()) {
                    return Err(BAD);
                }
                Member::Extra(name, r.value()?)
            }
            _ => return Err(BAD),
        };
        order.push(member);
    }
    Ok(Dangling {
        depends_on_id: depends_on_id.ok_or(BAD)?,
        kind,
        created_at,
        created_by,
        metadata,
        thread_id,
        order,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::parse;

    fn encode(build: impl FnOnce(&mut Writer)) -> Vec<u8> {
        let mut w = Writer::default();
        build(&mut w);
        w.finish()
    }

    #[test]
    fn dangling_codec_round_trips_and_rejects_forged_entries() {
        let raw = br#"{"issue_id":"ex-a","depends_on_id":"ex-b","type":"related","created_at":"t","created_by":"u","metadata":"{}","thread_id":"th","note":3}"#;
        let entry = Dangling::from_value(parse(raw).unwrap().value).unwrap();
        let bytes = encode(|w| write_dangling(w, std::slice::from_ref(&entry)));
        let mut r = Reader::new(&bytes);
        assert_eq!(read_dangling(&mut r), Ok(vec![entry]));
        r.done().unwrap();

        let forged_cases: [Vec<u8>; 7] = [
            encode(|w| {
                w.count(1);
                w.count(0);
            }),
            encode(|w| {
                w.count(1);
                w.count(1);
                w.byte(DEPENDS_ON_ID);
                w.text("");
            }),
            encode(|w| {
                w.count(1);
                w.count(2);
                w.byte(DEPENDS_ON_ID);
                w.text("ex-b");
                w.byte(DEPENDS_ON_ID);
                w.text("ex-c");
            }),
            encode(|w| {
                w.count(1);
                w.count(2);
                w.byte(DEPENDS_ON_ID);
                w.text("ex-b");
                w.byte(TYPE);
                w.value(&Value::Bool(true));
            }),
            encode(|w| {
                w.count(1);
                w.count(2);
                w.byte(DEPENDS_ON_ID);
                w.text("ex-b");
                w.byte(EXTRA);
                w.text("type");
                w.value(&Value::from("blocks"));
            }),
            encode(|w| {
                w.count(1);
                w.count(3);
                w.byte(DEPENDS_ON_ID);
                w.text("ex-b");
                w.byte(EXTRA);
                w.text("note");
                w.value(&Value::from(1));
                w.byte(EXTRA);
                w.text("note");
                w.value(&Value::from(2));
            }),
            encode(|w| {
                w.count(1);
                w.count(1);
                w.byte(99);
            }),
        ];
        for forged in forged_cases {
            let mut r = Reader::new(&forged);
            assert_eq!(read_dangling(&mut r), Err(BAD));
        }
    }
}
