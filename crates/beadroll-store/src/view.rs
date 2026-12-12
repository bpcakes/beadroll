use beadroll_core::id::EventId;
use beadroll_core::state::{KeySpace, State};

use crate::error::Error;
use crate::journal::load_pending;
use crate::projection::{outline, read_texts, state as full_state};
use crate::workspace::Workspace;

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ViewError {
    #[error("{0}")]
    Store(#[from] Error),
    #[error("{0}")]
    KeySpace(#[from] KeySpace),
}

#[derive(Debug)]
pub struct StoreView {
    pub state: State,
    pub placed_heads: Vec<EventId>,
    pub pending_attempts: usize,
}

pub fn view(ws: &Workspace) -> Result<State, ViewError> {
    let mut state = full_state(ws)?;
    pending_listed(ws, &mut state)?;
    Ok(state)
}

pub fn view_outline(ws: &Workspace) -> Result<State, ViewError> {
    let mut state = outline(ws)?;
    pending_listed(ws, &mut state)?;
    Ok(state)
}

pub fn view_issues<E: From<ViewError>>(
    ws: &Workspace,
    select: impl FnMut(&State) -> Result<Vec<EventId>, E>,
) -> Result<(State, Vec<EventId>), E> {
    let state = outline(ws).map_err(E::from)?;
    let (state, _, uids) = select_texts(ws, state, select, Vec::as_slice)?;
    Ok((state, uids))
}

pub fn view_after_write(
    ws: &Workspace,
    written: Option<State>,
    uids: &[EventId],
) -> Result<State, ViewError> {
    let state = match written {
        Some(state) => state,
        None => outline(ws)?,
    };
    let (state, _, _) = select_texts(ws, state, |_| Ok::<_, ViewError>(uids), |ids| ids)?;
    Ok(state)
}

pub fn view_selecting<T, E: From<ViewError>>(
    ws: &Workspace,
    select: impl FnMut(&State) -> Result<(T, Vec<EventId>), E>,
) -> Result<(State, T), E> {
    view_written_selecting(ws, outline(ws).map_err(E::from)?, select)
}

pub fn view_written_selecting<T, E: From<ViewError>>(
    ws: &Workspace,
    state: State,
    select: impl FnMut(&State) -> Result<(T, Vec<EventId>), E>,
) -> Result<(State, T), E> {
    let (state, _, (selected, _)) = select_texts(ws, state, select, |(_, uids)| uids)?;
    Ok((state, selected))
}

pub fn projection_selecting<T, E: From<ViewError>>(
    ws: &Workspace,
    select: impl FnMut(&State) -> Result<(T, Vec<EventId>), E>,
) -> Result<(StoreView, T), E> {
    let state = outline(ws).map_err(E::from)?;
    let (state, pending_attempts, (selected, _)) =
        select_texts(ws, state, select, |(_, uids)| uids)?;
    let placed_heads = state.placed_heads().to_vec();
    Ok((
        StoreView {
            state,
            placed_heads,
            pending_attempts,
        },
        selected,
    ))
}

fn select_texts<T, E: From<ViewError>>(
    ws: &Workspace,
    mut state: State,
    mut select: impl FnMut(&State) -> Result<T, E>,
    uids: impl Fn(&T) -> &[EventId],
) -> Result<(State, usize, T), E> {
    let pending = pending_listed(ws, &mut state).map_err(E::from)?;
    let selected = select(&state)?;
    if read_texts(ws, &mut state, uids(&selected).iter().copied()) {
        return Ok((state, pending, selected));
    }
    let mut state = full_state(ws).map_err(E::from)?;
    let pending = pending_listed(ws, &mut state).map_err(E::from)?;
    let selected = select(&state)?;
    Ok((state, pending, selected))
}

pub(crate) fn pending_listed(ws: &Workspace, state: &mut State) -> Result<usize, ViewError> {
    ws.settings.failpoints.hit("view.before-load-pending");
    state.clear_unconfirmed();
    let attempts = load_pending(ws)?;
    let count = attempts.len();
    for attempt in &attempts {
        for event in attempt {
            state.add_unconfirmed(event);
        }
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use beadroll_core::id::EventId;
    use beadroll_core::json::Fields;
    use beadroll_test_support::events::{Event, id, writer_id};

    use super::{
        pending_listed, projection_selecting, view_after_write, view_issues, view_outline,
        view_selecting,
    };
    use crate::journal::{append_events, encode_events, pending_dir, pending_paths};
    use crate::projection::texts_path;
    use crate::{Configuration, Settings, Workspace};

    fn seeded_workspace(home: &std::path::Path) -> (Workspace, EventId) {
        let mut settings = Settings::at_home(home, None);
        settings.build = Some("test-build".to_owned());
        let ws = Workspace::new(
            Arc::new(settings),
            "store",
            None,
            None,
            Configuration::default(),
        )
        .unwrap();
        let issue_id = EventId::parse(&id(2)).unwrap();
        let init = Event::new(&id(1), "init")
            .replica("aa000001")
            .without("issue")
            .data(Fields::new().with("prefix", "ex").into_value())
            .json();
        let create = Event::new(&id(2), "create")
            .replica("aa000001")
            .deps(&[&id(1)])
            .data(
                Fields::new()
                    .with("key", "ex-1")
                    .with(
                        "fields",
                        Fields::new()
                            .with("title", "First")
                            .with("description", "Body text")
                            .with("issue_type", "task")
                            .with("priority", 2)
                            .with("status", "open"),
                    )
                    .into_value(),
            )
            .json();
        append_events(&ws, writer_id("aa000001"), [init, create]).unwrap();
        (ws, issue_id)
    }

    #[test]
    fn pending_listed_is_idempotent_and_counts_attempt_files_once() {
        let home = tempfile::tempdir().unwrap();
        let (ws, uid) = seeded_workspace(home.path());
        std::fs::create_dir_all(pending_dir(&ws)).unwrap();
        let attempt = [
            Event::claim(&id(3), "online", 1)
                .replica("aa000001")
                .deps(&[&id(2)])
                .issue(&id(2))
                .json(),
            Event::new(&id(4), "set")
                .replica("aa000001")
                .deps(&[&id(3)])
                .issue(&id(2))
                .data(
                    Fields::new()
                        .with("fields", Fields::new().with("title", "Next"))
                        .into_value(),
                )
                .json(),
        ];
        let (path, _) = pending_paths(&ws, &attempt).unwrap();
        std::fs::write(path, encode_events(&attempt).unwrap()).unwrap();

        let mut st = view_outline(&ws).unwrap();
        assert_eq!(st.issue(uid).unwrap().unconfirmed().len(), 2);
        let first = pending_listed(&ws, &mut st).unwrap();
        let second = pending_listed(&ws, &mut st).unwrap();
        assert_eq!(first, 1);
        assert_eq!(second, 1);
        assert_eq!(st.issue(uid).unwrap().unconfirmed().len(), 2);

        let st = view_after_write(&ws, Some(st), &[uid]).unwrap();
        assert!(st.issue(uid).unwrap().hydrated().is_ok());
        assert_eq!(st.issue(uid).unwrap().unconfirmed().len(), 2);
    }

    #[test]
    fn selecting_views_re_run_selector_on_text_cache_fallback() {
        let home = tempfile::tempdir().unwrap();
        let (ws, uid) = seeded_workspace(home.path());
        let clear_texts = || {
            let outline = view_outline(&ws).unwrap();
            std::fs::remove_file(texts_path(&ws)).unwrap();
            outline
        };
        clear_texts();

        let mut calls = 0usize;
        let (st, selected_uid) = view_selecting::<_, super::ViewError>(&ws, |st| {
            calls += 1;
            let found = st.resolve("ex-1").unwrap().uid();
            Ok((found, vec![found]))
        })
        .unwrap();
        assert_eq!(calls, 2);
        assert_eq!(selected_uid, uid);
        assert!(st.issue(uid).unwrap().hydrated().is_ok());

        clear_texts();
        let mut selections = 0;
        let (st, uids) = view_issues::<super::ViewError>(&ws, |st| {
            selections += 1;
            Ok(vec![st.resolve("ex-1").unwrap().uid(); selections])
        })
        .unwrap();
        assert_eq!(uids, [uid, uid]);
        assert!(st.issue(uid).unwrap().hydrated().is_ok());

        let written = clear_texts();
        let mut written_calls = 0;
        let (st, count) =
            super::view_written_selecting::<_, super::ViewError>(&ws, written, |_| {
                written_calls += 1;
                Ok((written_calls, vec![uid]))
            })
            .unwrap();
        assert_eq!(count, 2);
        assert!(st.issue(uid).unwrap().hydrated().is_ok());

        let written = clear_texts();
        let st = view_after_write(&ws, Some(written), &[uid]).unwrap();
        assert!(st.issue(uid).unwrap().hydrated().is_ok());

        clear_texts();
        let st = view_after_write(&ws, None, &[uid, uid]).unwrap();
        assert!(st.issue(uid).unwrap().hydrated().is_ok());

        clear_texts();
        let mut proj_calls = 0usize;
        let (store_view, key) = projection_selecting::<_, super::ViewError>(&ws, |st| {
            proj_calls += 1;
            let issue = st.resolve("ex-1").unwrap();
            Ok((issue.key().to_owned(), vec![issue.uid()]))
        })
        .unwrap();
        assert_eq!(proj_calls, 2);
        assert_eq!(key, "ex-1");
        assert_eq!(store_view.pending_attempts, 0);
        assert_eq!(store_view.placed_heads, [uid]);
        assert!(store_view.state.issue(uid).unwrap().hydrated().is_ok());
    }

    #[test]
    fn projection_selecting_reads_warm_placed_heads_without_loading_index() {
        let home = tempfile::tempdir().unwrap();
        let (ws, uid) = seeded_workspace(home.path());
        let _ = view_outline(&ws).unwrap();

        let mut reader_settings =
            Settings::at_home(home.path(), Some("projection.read-index@always=sleep(0)"));
        reader_settings.build = Some("test-build".to_owned());
        let reader = Workspace::new(
            Arc::new(reader_settings),
            "store",
            None,
            None,
            Configuration::default(),
        )
        .unwrap();

        let (store_view, key) = projection_selecting::<_, super::ViewError>(&reader, |st| {
            let issue = st.resolve("ex-1").unwrap();
            Ok((issue.key().to_owned(), vec![issue.uid()]))
        })
        .unwrap();
        assert_eq!(key, "ex-1");
        assert_eq!(store_view.placed_heads, [uid]);
        assert_eq!(reader.settings.failpoints.hits("projection.read-index"), 0);
        assert!(store_view.state.issue(uid).unwrap().hydrated().is_ok());
    }
}
