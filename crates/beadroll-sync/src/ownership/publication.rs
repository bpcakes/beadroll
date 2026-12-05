//! What an ownership command records of what the remote holds: the counts of a store it
//! published, the counts its round's merge saw, and the counts a refused or empty command's fetch
//! brought in. Recording them is bookkeeping, as `note_sync` is, and never turns an answer into a
//! failure. Counting the journals of a store just published (`published`) reads them, which can
//! fail, and that error is returned to the caller to weigh: a fence's settling ignores it, and a
//! confirmed claim returns it.

use std::collections::HashMap;
use std::ffi::OsStr;

use beadroll_core::json::{Int, Object, Value};
use beadroll_store::{Endpoint, MetadataRead, PublicationState, Workspace, published_to};

use crate::error::Error;
use crate::link::Link;

/// The remote has all of this store (after a push made under the current store lock): record
/// local counts as published and clear the unpublished flag. A failure to count the store's
/// journals is returned before anything is recorded.
pub(super) fn published(
    ws: &Workspace,
    link: &mut Link<'_>,
    remote: &Endpoint,
) -> Result<(), Error> {
    let counts = link.published_counts()?;
    ws.note_sync(remote, &[("published", Value::from(counts))]);
    ws.set_wrote(PublicationState::Published);
    Ok(())
}

/// Records the remote counts observed by this round's merge (used when recognising an accepted
/// receipt or recovering a lost acknowledgement without pushing under this lock, so intervening
/// local offline writes remain counted as unpublished). Entries are ordered identically to
/// [`Link::published_counts`]: all segments first, then all claims, each in path-component order.
pub(super) fn note_remote_published(
    ws: &Workspace,
    remote: &Endpoint,
    counts: &HashMap<String, usize>,
) {
    let mut sorted: Vec<(&str, usize)> = counts.iter().map(|(k, &v)| (k.as_str(), v)).collect();
    sorted.sort_unstable_by(|&(a, _), &(b, _)| {
        a.ends_with(".json")
            .cmp(&b.ends_with(".json"))
            .then_with(|| a.split('/').cmp(b.split('/')))
    });
    let mut published = Object::new();
    for (name, held) in sorted {
        published.insert(name.to_owned(), Value::from(held as i64));
    }
    ws.note_sync(remote, &[("published", Value::from(published))]);
    ws.set_wrote(PublicationState::Published);
}

/// A command refused after its fetch merged the remote in, or one that went through with nothing
/// of ownership to push (a claim of an issue already held, `claim --next` with nothing ready): each
/// file the remote holds is published as far as the remote holds it, raised and never lowered, so
/// that what the fetch brought (another machine's events) is not counted as this machine's to
/// publish, while what is only here still is. Only `endpoint`'s counts are raised, and saved with
/// it as their place (`published_to`), as `note_sync` saves its own. Counts of another place are
/// left as they are, and so are counts with no place recorded when a remote is `named` for this
/// call: those are the usual remote's, as `unpublished_count` reads them. Bookkeeping, as
/// `note_sync` is: it never turns the refusal into another failure, nor the answer into one.
pub(super) fn note_fetched(
    ws: &Workspace,
    endpoint: &Endpoint,
    named: Option<&OsStr>,
    remote: &HashMap<String, usize>,
) {
    let Ok(meta) = ws.metadata(MetadataRead::Lenient) else {
        return;
    };
    let theirs = match meta.value("published_to") {
        Some(to) => *to == published_to(ws, endpoint),
        None => named.is_none(),
    };
    if !theirs {
        return;
    }
    let counts = meta.published();
    let mut updated = Vec::new();
    let mut added = Vec::new();
    for (name, &held) in remote {
        let held = Int::from(held as i64);
        let kept = counts.and_then(|counts| counts.count(name));
        if kept.is_none_or(|kept| kept < held) {
            if counts.is_some_and(|counts| counts.contains_key(name)) {
                updated.push((name.as_str(), held));
            } else {
                added.push((name.as_str(), held));
            }
        }
    }
    if updated.is_empty() && added.is_empty() {
        drop(meta);
        let _ = ws.drop_remembered_origin();
        return;
    }
    added.sort_unstable_by_key(|&(name, _)| name);
    let mut published = match (*meta).clone().into_object().shift_remove("published") {
        Some(Value::Object(published)) => *published,
        _ => Object::new(),
    };
    drop(meta);
    for (name, held) in updated.into_iter().chain(added) {
        published.insert(name.to_owned(), Value::Int(held));
    }
    let place = ("published_to", published_to(ws, endpoint));
    let _ = ws.save_meta(&[("published", Value::from(published)), place]);
}
