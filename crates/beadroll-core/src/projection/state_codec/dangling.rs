use std::collections::HashSet;

use super::super::codec::{Reader, Unreadable, Writer};
use crate::json::Value;
use crate::state::dangling::{Member, RawType};
use crate::state::{Dangling, DanglingList};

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

pub(super) fn write_dangling(w: &mut Writer, entries: &DanglingList) {
    w.count(entries.len());
    for dep in entries {
        w.count(dep.order.len());
        for member in &dep.order {
            match member {
                Member::DependsOnId => {
                    w.byte(DEPENDS_ON_ID);
                    w.text(&dep.depends_on_id);
                }
                Member::Type => {
                    w.byte(TYPE);
                    match &dep.raw_type {
                        RawType::Text(text) => w.optional_text(Some(text.as_str())),
                        RawType::Absent | RawType::Null => w.optional_text(None),
                    }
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

pub(super) fn read_dangling(r: &mut Reader<'_>) -> Result<DanglingList, Unreadable> {
    let n = r.count()?;
    let mut entries = Vec::with_capacity(n);
    for _ in 0..n {
        entries.push(read_one(r)?);
    }
    Ok(DanglingList::from(entries))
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
    let mut raw_type = RawType::Absent;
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
                raw_type = match r.optional_text()? {
                    Some(text) => RawType::Text(text),
                    None => RawType::Null,
                };
                Member::Type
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
        raw_type,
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
    use crate::json::{Format, parse, write};

    fn encode(build: impl FnOnce(&mut Writer)) -> Vec<u8> {
        let mut w = Writer::default();
        build(&mut w);
        w.finish()
    }

    #[test]
    fn dangling_codec_round_trips_all_type_states_and_preserves_export_bytes() {
        let inputs = [
            r#"{"depends_on_id":"ex-absent"}"#,
            r#"{"depends_on_id":"ex-null","type":null}"#,
            r#"{"depends_on_id":"ex-empty","type":""}"#,
            r#"{"issue_id":"ex-a","depends_on_id":"ex-b","type":"related","created_at":"t","created_by":"u","metadata":"{}","thread_id":"th","note":3}"#,
        ];
        let entries = DanglingList::from(
            inputs
                .iter()
                .map(|raw| Dangling::from_value(parse(raw.as_bytes()).unwrap().value).unwrap())
                .collect::<Vec<_>>(),
        );
        let bytes = encode(|w| write_dangling(w, &entries));
        let mut r = Reader::new(&bytes);
        let decoded = read_dangling(&mut r).unwrap();
        r.done().unwrap();
        assert_eq!(decoded, entries);
        for (raw, (before, after)) in inputs.iter().zip(entries.iter().zip(decoded.iter())) {
            assert_eq!(after.kind(), before.kind(), "{raw}");
            assert_eq!(
                write(&Value::from(after), Format::COMPACT).unwrap(),
                *raw,
                "{raw}"
            );
            assert_eq!(
                write(
                    &Value::from(after.to_exported_object("ex-a")),
                    Format::COMPACT
                )
                .unwrap(),
                write(
                    &Value::from(before.to_exported_object("ex-a")),
                    Format::COMPACT
                )
                .unwrap(),
                "{raw}"
            );
        }
    }

    #[test]
    fn dangling_codec_rejects_forged_entries() {
        let forged_cases: [(Vec<u8>, Unreadable); 7] = [
            (
                encode(|w| {
                    w.count(1);
                    w.count(0);
                }),
                BAD,
            ),
            (
                encode(|w| {
                    w.count(1);
                    w.count(1);
                    w.byte(DEPENDS_ON_ID);
                    w.text("");
                }),
                BAD,
            ),
            (
                encode(|w| {
                    w.count(1);
                    w.count(2);
                    w.byte(DEPENDS_ON_ID);
                    w.text("ex-b");
                    w.byte(DEPENDS_ON_ID);
                    w.text("ex-c");
                }),
                BAD,
            ),
            (
                encode(|w| {
                    w.count(1);
                    w.count(2);
                    w.byte(DEPENDS_ON_ID);
                    w.text("ex-b");
                    w.byte(TYPE);
                    w.byte(2);
                }),
                Unreadable("a flag"),
            ),
            (
                encode(|w| {
                    w.count(1);
                    w.count(2);
                    w.byte(DEPENDS_ON_ID);
                    w.text("ex-b");
                    w.byte(EXTRA);
                    w.text("type");
                    w.value(&Value::from("blocks"));
                }),
                BAD,
            ),
            (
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
                BAD,
            ),
            (
                encode(|w| {
                    w.count(1);
                    w.count(1);
                    w.byte(99);
                }),
                BAD,
            ),
        ];
        for (forged, expected) in forged_cases {
            let mut r = Reader::new(&forged);
            assert_eq!(read_dangling(&mut r), Err(expected));
        }
    }
}
