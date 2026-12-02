//! `edit.applyBatch`: one undo step, all or nothing, stale batches refused, binds between steps.

use serde_json::{Value, json};

use crate::Session;

fn demo() -> Session {
    let mut s = Session::default();
    s.execute("file.openDemoProject", json!({})).unwrap();
    s
}

fn seq(s: &mut Session) -> Value {
    s.execute("sequence.inspect", json!({})).unwrap()
}

/// A title, then its fill colour and a Track Matte Key on it, all through binds.
fn title_steps() -> Value {
    json!([
        {"id": "graphics.newText", "params": {"text": "EDITOR", "track": 1, "time": 0, "seconds": 2}, "bind": {"as": "title", "field": "clip"}},
        {"id": "graphics.set", "params": {"clip": "$title", "props": {"fill_color": "#E5241B"}}},
        {"id": "effects.apply", "params": {"clips": ["$title"], "effect": "track_matte"}, "bind": [{"as": "tm", "field": "applied[0].index"}, {"as": "fx", "field": "applied.0"}]},
        {"id": "effects.setParam", "params": {"clip": "$title", "effect": "$tm", "param": "composite", "value": "Matte Luma"}},
    ])
}

#[test]
fn a_batch_is_one_undo_step() {
    let mut s = demo();
    let before = seq(&mut s);
    let undo_len = s.history.undo.len();
    let rev = s.revision;
    let r = s.execute("edit.applyBatch", json!({"steps": title_steps(), "expectedRevision": rev, "label": "Billboard EDITOR"})).unwrap();
    assert_eq!(r["steps"], 4);
    assert!(r["revision"].as_u64().unwrap() > rev);
    assert_eq!(r["bound"]["fx"]["effect"], "track_matte");
    let clip = r["bound"]["title"].as_u64().unwrap();
    assert_eq!(s.history.undo.len(), undo_len + 1, "four edits, one History entry");
    assert_eq!(s.history.undo.last().unwrap().0, "Billboard EDITOR");
    assert!(seq(&mut s).to_string().contains("track_matte"));
    s.execute("edit.undo", json!({})).unwrap();
    let after_undo = seq(&mut s);
    assert_eq!(after_undo["video"], before["video"], "one Undo removes the whole batch");
    s.execute("edit.redo", json!({})).unwrap();
    assert!(seq(&mut s)["video"].to_string().contains(&format!("\"clip\":{clip}")));
}

#[test]
fn a_failing_step_rolls_everything_back() {
    let mut s = demo();
    let before = seq(&mut s);
    let (undo_len, journal_len) = (s.history.undo.len(), s.journal.len());
    let mut steps = title_steps();
    steps.as_array_mut().unwrap().push(json!({"id": "effects.setParam", "params": {"clip": "$title", "effect": "$tm", "param": "no_such_param", "value": 1}}));
    let e = s.execute("edit.applyBatch", json!({"steps": steps})).unwrap_err().to_string();
    assert!(e.contains("step 4") && e.contains("nothing was applied"), "{e}");
    assert_eq!(seq(&mut s), before, "project, selection and playhead as before");
    assert_eq!(s.history.undo.len(), undo_len);
    assert_eq!(s.journal.len(), journal_len + 0, "rolled-back steps leave no journal entries");
}

#[test]
fn a_stale_batch_is_refused_before_anything_runs() {
    let mut s = demo();
    let before = seq(&mut s);
    let rev = s.revision;
    let e = s.execute("edit.applyBatch", json!({"steps": title_steps(), "expectedRevision": rev + 1})).unwrap_err().to_string();
    assert!(e.contains(&format!("stale revision: expected {}, current {rev}", rev + 1)), "{e}");
    assert_eq!(s.revision, rev, "a stale refusal changes nothing, not even the revision");
    assert_eq!(seq(&mut s), before);
}

#[test]
fn looking_around_does_not_make_a_batch_stale() {
    let mut s = demo();
    let rev = s.revision;
    s.execute("playhead.set", json!({"seconds": 2})).unwrap();
    s.execute("sequence.inspect", json!({})).unwrap();
    s.execute("project.inspect", json!({})).unwrap();
    assert_eq!(s.revision, rev, "playhead moves and inspects are not project changes");
    s.execute("edit.applyBatch", json!({"steps": title_steps(), "expectedRevision": rev})).unwrap();
}

#[test]
fn refused_steps_and_bad_binds_change_nothing() {
    let mut s = demo();
    let before = seq(&mut s);
    let rev = s.revision;
    for steps in [
        json!([{"id": "graphics.newText", "params": {"text": "X"}}, {"id": "file.save", "params": {"path": "/tmp/x.fcproj"}}]),
        json!([{"id": "edit.undo"}]),
        json!([{"id": "edit.applyBatch", "params": {"steps": []}}]),
        json!([{"id": "export.queue.add", "params": {}}]),
        json!([{"id": "history.clear"}]),
        json!([{"id": "window.workspace.color"}]),
        json!([{"id": "markers.exportCsv", "params": {"path": "/tmp/m.csv"}}]),
        json!([{"id": "file.import", "params": {"paths": [], "replace": true}}]),
        json!([{"id": "no.such.command"}]),
        json!([{"id": "graphics.set", "params": {"clip": "$later"}}, {"id": "graphics.newText", "bind": {"as": "later", "field": "clip"}}]),
        json!([{"id": "graphics.newText", "bind": {"as": "9bad"}}]),
    ] {
        let e = s.execute("edit.applyBatch", json!({"steps": steps.clone()})).unwrap_err();
        assert!(e.to_string().contains("step"), "{steps}: {e}");
        assert_eq!(s.revision, rev, "{steps}: checked before anything ran");
    }
    assert_eq!(seq(&mut s), before);
}

#[test]
fn literal_dollar_text_and_missing_fields() {
    let mut s = demo();
    let r = s
        .execute("edit.applyBatch", json!({"steps": [{"id": "graphics.newText", "params": {"text": "$$100s", "track": 1, "time": 0}, "bind": {"as": "t", "field": "clip"}}]}))
        .unwrap();
    let clip = r["bound"]["t"].as_u64().unwrap();
    let list = s.execute("graphics.list", json!({"clip": clip})).unwrap();
    assert_eq!(list["layers"][0]["text"], "$100s");
    let e = s.execute("edit.applyBatch", json!({"steps": [{"id": "graphics.newText", "params": {"text": "x"}, "bind": {"as": "t", "field": "nope"}}]})).unwrap_err();
    assert!(e.to_string().contains("bind `t`"), "{e}");
}

#[test]
fn a_failed_batch_keeps_a_clean_project_clean() {
    let mut s = demo();
    s.saved_revision = s.revision; // as after a save
    assert!(!s.is_dirty());
    let mut steps = title_steps();
    steps.as_array_mut().unwrap().push(json!({"id": "effects.apply", "params": {"clips": ["$title"], "effect": "no_such_effect"}}));
    assert!(s.execute("edit.applyBatch", json!({"steps": steps})).is_err());
    assert!(!s.is_dirty(), "a rolled-back batch is not an edit");
}

#[test]
fn the_first_step_does_not_fold_into_the_users_last_edit() {
    let mut s = demo();
    let t = s.execute("graphics.newText", json!({"text": "A", "track": 1, "time": 0})).unwrap()["clip"].as_u64().unwrap();
    // the user drags the size: one merged undo step
    s.execute("graphics.set", json!({"clip": t, "props": {"size": 120}, "merge": true, "begin": true})).unwrap();
    let undo_len = s.history.undo.len();
    let r = s
        .execute("edit.applyBatch", json!({"label": "Agent size", "steps": [{"id": "graphics.set", "params": {"clip": t, "props": {"size": 160}, "merge": true}}]}))
        .unwrap();
    assert_eq!(r["undoSteps"], 1, "{r}");
    assert_eq!(s.history.undo.len(), undo_len + 1);
    assert_eq!(s.history.undo.last().unwrap().0, "Agent size");
    s.execute("edit.undo", json!({})).unwrap();
    let size = s.execute("graphics.list", json!({"clip": t})).unwrap().to_string();
    assert!(!size.contains("160"), "undo removed only the batch: {size}");
}

#[test]
fn an_empty_batch_reports_the_tokens() {
    let mut s = demo();
    let r = s.execute("edit.applyBatch", json!({"steps": []})).unwrap();
    assert_eq!(r["changed"], false);
    assert_eq!(r["undoSteps"], 0);
    assert_eq!(r["revision"], s.revision);
    let doc = r["document"].as_u64().unwrap();
    let e = s.execute("edit.applyBatch", json!({"steps": [], "expectedDocument": doc + 1})).unwrap_err().to_string();
    assert!(e.contains("stale document"), "{e}");
}
