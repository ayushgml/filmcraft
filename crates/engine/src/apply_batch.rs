//! `edit.applyBatch`: several commands as one undo step, all or nothing, optionally against the
//! project revision the caller last saw.
//!
//! For agents that drive the app while a person may be editing too: the agent reads the project
//! (`project.inspect` reports `revision`), plans its steps and sends them in one call with
//! `expectedRevision`. If anything changed the project in between, the batch is refused before it
//! touches anything ("stale revision: expected X, current Y"). Otherwise the steps run inside
//! [`Session::edit_group`]: they become one entry in the History panel (one Undo removes them all),
//! and if any step fails every change is rolled back and the error names the step.
//!
//! A step can use what an earlier step returned: `"bind": {"as": "title", "field": "clip"}` (or a
//! list of them) stores that field of its result, and a later param string `"$title"`,
//! `"$media.items[0]"` or `"$fx.applied.0.index"` is replaced by it. `"$$text"` is the literal
//! `"$text"`. An unbound name or a missing field fails the batch.
//!
//! Note on `revision`: it counts project changes (frame caches key on it). A refused stale batch
//! changes nothing; a batch that fails partway restores the project, selection, history, journal,
//! merge state and saved/dirty state exactly, but the revision moves on (the rollback is itself a
//! new project snapshot). Read the current revision from the error or `project.inspect` to retry.
//! `document` (the result's, or `expectedDocument`) tells one opened project from the next.
//!
//! Known limits (prototype): each step still publishes its intermediate project to autosave and to
//! live playback as it runs, and queues its own change event; a refused or failed batch is
//! reported as a message string (`stale revision: expected X, current Y`, `step N `id` failed`),
//! not a typed error; the command dispatcher settles trim playback and polls mask jobs before the
//! stale check runs.

use serde_json::{Map, Value, json};

use crate::commands::{CommandSpec, NamedKeys, always, bad, str_p};
use crate::{EngineError, Result, Session};

const ID: &str = "edit.applyBatch";
/// More steps than any compiled edit needs; keeps one call's history snapshot bounded.
const MAX_STEPS: usize = 500;

/// Default deny: a step runs only if its command is read-only (a query) or audited for running
/// inside one undoable, roll-back-able edit. Not admitted: anything that replaces or writes the
/// document or other files, starts background jobs that finish after the batch, manages the
/// history, or changes app UI. Extend the lists only after checking the command's side effects.
const ADMITTED_PREFIXES: &[&str] = &["timeline.", "graphics.", "effects.", "captions.", "clip.", "markers.", "masks."];
const ADMITTED: &[&str] = &[
    "file.import",
    "file.newSequence",
    "file.newBin",
    "sequence.open",
    "sequence.settings",
    "sequence.addTracks",
    "sequence.deleteTracks",
    "sequence.deleteTrack",
    "sequence.addEdit",
    "sequence.addEditAllTracks",
    "sequence.applyVideoTransition",
    "sequence.applyAudioTransition",
    "sequence.setTransition",
    "sequence.removeTransition",
    "sequence.lift",
    "sequence.extract",
    "sequence.closeGap",
    "playhead.set",
];
/// Inside the admitted families, but writing files, starting jobs or touching other documents.
const NOT_ADMITTED: &[&str] = &[
    "captions.export",
    "markers.exportCsv",
    "masks.track",
    "graphics.template.export",
    "graphics.template.install",
    "graphics.template.thumbnail",
    "clip.interpretFootage",
];

pub(crate) fn commands() -> Vec<CommandSpec> {
    vec![CommandSpec {
        id: ID,
        label: "Apply Batch",
        menu: &[],
        shortcut: None,
        params: r#"{"steps":[{"id":str,"params":{..}?,"bind":{"as":name,"field":"a.b[0]"?}|[..]?}] (one undo step; all or nothing; a param "$name" / "$name.field" reads an earlier bind, "$$x" is the text "$x"; editing, graphics, effects, captions, markers, masks, import and sequence-structure commands and queries only),"expectedRevision":u64? (refused as stale unless the project is at this revision),"expectedDocument":u64? (and this document: the result's `document`),"label":str="Apply Batch" (the History entry)} → {revision, document, changed, undoSteps, results, bound}; steps [] just reports revision and document"#,
        enabled: always,
        run,
        journal: true,
        named: NamedKeys::NONE,
    }]
}

struct Step<'a> {
    id: &'a str,
    params: Value,
    binds: Vec<(String, String)>,
}

/// Why `id` with `params` can't be a batch step, if it can't.
fn not_admitted(spec: &CommandSpec, params: &Value) -> Option<&'static str> {
    let id = spec.id;
    if id == ID {
        return Some("batches don't nest");
    }
    if !spec.journal {
        return None; // a query: reads only
    }
    if NOT_ADMITTED.contains(&id) || !(ADMITTED.contains(&id) || ADMITTED_PREFIXES.iter().any(|p| id.starts_with(p))) {
        return Some("it is not audited for batches (it opens, saves or exports files, starts a background job, manages Undo or changes the UI)");
    }
    if id == "file.import" && params.get("replace").and_then(Value::as_bool) == Some(true) {
        return Some("`replace: true` starts a new project");
    }
    None
}

fn run(s: &mut Session, p: &Value) -> Result<Value> {
    let raw = p.get("steps").and_then(Value::as_array).ok_or_else(|| bad(ID, "need `steps`: [{id, params?, bind?}]"))?;
    if raw.len() > MAX_STEPS {
        return Err(bad(ID, format!("{} steps; at most {MAX_STEPS} in one batch", raw.len())));
    }
    // Check every step before anything runs: a malformed batch changes nothing.
    let mut steps = Vec::with_capacity(raw.len());
    let mut bound: Vec<String> = Vec::new();
    for (i, st) in raw.iter().enumerate() {
        let id = st.get("id").and_then(Value::as_str).ok_or_else(|| bad(ID, format!("step {i}: need `id`")))?;
        let spec = crate::commands::find(id).ok_or_else(|| bad(ID, format!("step {i}: unknown command `{id}`")))?;
        let params = st.get("params").cloned().unwrap_or_else(|| json!({}));
        if !params.is_object() {
            return Err(bad(ID, format!("step {i}: `params` must be an object")));
        }
        if let Some(why) = not_admitted(spec, &params) {
            return Err(bad(ID, format!("step {i}: `{id}` can't run inside a batch: {why}")));
        }
        for name in ref_names(&params) {
            if !bound.iter().any(|b| b == name) {
                return Err(bad(ID, format!("step {i}: `${name}` is not bound by an earlier step (write $$ for a literal $)")));
            }
        }
        let binds = parse_binds(st.get("bind")).map_err(|m| bad(ID, format!("step {i}: {m}")))?;
        bound.extend(binds.iter().map(|(n, _)| n.clone()));
        steps.push(Step { id, params, binds });
    }
    let check = |key: &str, current: u64, what: &str| -> Result<()> {
        match p.get(key).filter(|v| !v.is_null()) {
            None => Ok(()),
            Some(v) => {
                let expected = v.as_u64().ok_or_else(|| bad(ID, format!("`{key}` must be a non-negative integer")))?;
                if expected == current { Ok(()) } else { Err(EngineError::Other(format!("stale {what}: expected {expected}, current {current}; nothing was applied"))) }
            }
        }
    };
    // a project opened or created since the caller looked is another document, whatever its revision
    check("expectedDocument", s.document_epoch, "document")?;
    check("expectedRevision", s.revision, "revision")?;
    let label = str_p(p, "label").map(str::trim).filter(|l| !l.is_empty()).unwrap_or("Apply Batch").to_string();

    // What a failed batch must leave exactly as it found it, beyond what `edit_group` restores.
    let was_clean = s.revision == s.saved_revision;
    let merge_key = s.history.merge_key.take(); // a first step must not fold into the user's last edit
    let journal = if s.journal.len() + steps.len() >= 9_000 { Some(s.journal.clone()) } else { None };
    let (journal_len, undo_len, project_before) = (s.journal.len(), s.history.undo.len(), s.project.clone());

    let r = s.edit_group(&label, |s| {
        let mut env = Map::new();
        let mut results = Vec::with_capacity(steps.len());
        for (i, st) in steps.iter().enumerate() {
            let fail = |e: String| EngineError::Other(format!("step {i} `{}` failed: {e}; nothing was applied", st.id));
            let params = resolve(&st.params, &env).map_err(fail)?;
            let r = s.execute(st.id, params).map_err(|e| fail(e.to_string()))?;
            // an import that could not read some file reports it and still succeeds: not in a batch
            if st.id == "file.import" && r.get("errors").and_then(Value::as_array).is_some_and(|e| !e.is_empty()) {
                return Err(fail(format!("could not import: {}", short(&r["errors"]))));
            }
            for (name, path) in &st.binds {
                let v = field(&r, path).ok_or_else(|| fail(format!("bind `{name}`: no `{path}` in the result {}", short(&r))))?;
                env.insert(name.clone(), v);
            }
            results.push(r);
        }
        Ok((results, env))
    });
    match r {
        Ok((results, env)) => {
            let changed = !std::sync::Arc::ptr_eq(&project_before, &s.project);
            if !changed {
                s.history.merge_key = merge_key; // nothing happened: the user's gesture may go on merging
            }
            Ok(json!({
                "revision": s.revision,
                "document": s.document_epoch,
                "label": label,
                "changed": changed,
                "undoSteps": u8::from(changed && s.history.undo.len() >= undo_len.min(s.history.limit) && s.history.undo.last().is_some_and(|u| u.0 == label)),
                "steps": results.len(),
                "results": results,
                "bound": env,
            }))
        }
        Err(e) => {
            // the rolled-back steps were journaled as they ran (as trim playback does on cancel)
            match journal {
                Some(j) => s.journal = j,
                None => s.journal.truncate(journal_len),
            }
            s.history.merge_key = merge_key;
            // the rollback is a new snapshot (frame caches refresh), not an edit: a clean project stays clean
            if was_clean {
                s.saved_revision = s.revision;
            }
            Err(e)
        }
    }
}

fn short(v: &Value) -> String {
    let t = v.to_string();
    if t.len() > 200 { format!("{}…", &t[..t.floor_char_boundary(200)]) } else { t }
}

fn is_name(s: &str) -> bool {
    let mut c = s.chars();
    c.next().is_some_and(|f| f.is_ascii_alphabetic() || f == '_') && c.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn parse_binds(v: Option<&Value>) -> std::result::Result<Vec<(String, String)>, String> {
    let one = |b: &Value| -> std::result::Result<(String, String), String> {
        let name = b.get("as").and_then(Value::as_str).filter(|n| is_name(n)).ok_or("`bind` needs `as`: a name (letters, digits, _)")?;
        let path = match b.get("field") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(f)) => f.clone(),
            Some(_) => return Err("`bind.field` must be a path string".into()),
        };
        Ok((name.to_string(), path))
    };
    match v {
        None | Some(Value::Null) => Ok(vec![]),
        Some(Value::Array(a)) => a.iter().map(one).collect(),
        Some(b @ Value::Object(_)) => Ok(vec![one(b)?]),
        Some(_) => Err("`bind` must be {as, field?} or a list of them".into()),
    }
}

/// `"$name.a[0].b"` → `("name", ".a[0].b")`; `None` for anything else (plain text, `"$$x"`, `"$100"`).
fn parse_ref(s: &str) -> Option<(&str, &str)> {
    let rest = s.strip_prefix('$')?;
    if rest.starts_with('$') {
        return None;
    }
    let end = rest.find(['.', '[']).unwrap_or(rest.len());
    let (name, path) = rest.split_at(end);
    if !is_name(name) {
        return None;
    }
    // path: (.seg | [digits])* with seg = [A-Za-z0-9_]+
    let mut chars = path.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '.' => {
                let mut n = 0;
                while chars.peek().is_some_and(|ch| ch.is_ascii_alphanumeric() || *ch == '_') {
                    chars.next();
                    n += 1;
                }
                if n == 0 {
                    return None;
                }
            }
            '[' => {
                let mut n = 0;
                while chars.peek().is_some_and(char::is_ascii_digit) {
                    chars.next();
                    n += 1;
                }
                if n == 0 || chars.next() != Some(']') {
                    return None;
                }
            }
            _ => return None,
        }
    }
    Some((name, path))
}

fn ref_names(v: &Value) -> Vec<&str> {
    match v {
        Value::String(s) => parse_ref(s).map(|(n, _)| vec![n]).unwrap_or_default(),
        Value::Array(a) => a.iter().flat_map(ref_names).collect(),
        Value::Object(m) => m.values().flat_map(ref_names).collect(),
        _ => vec![],
    }
}

/// The value at `path` (`a.b[0]`, `a.b.0`, empty = all of it).
fn field(v: &Value, path: &str) -> Option<Value> {
    let path = path.replace('[', ".").replace(']', "");
    let mut cur = v;
    for seg in path.split('.').filter(|s| !s.is_empty()) {
        cur = match cur {
            Value::Array(a) => a.get(seg.parse::<usize>().ok()?)?,
            Value::Object(m) => m.get(seg)?,
            _ => return None,
        };
    }
    Some(cur.clone())
}

fn resolve(v: &Value, env: &Map<String, Value>) -> std::result::Result<Value, String> {
    Ok(match v {
        Value::String(s) if s.starts_with("$$") => Value::String(s[1..].to_string()),
        Value::String(s) => match parse_ref(s) {
            Some((name, path)) => {
                let base = env.get(name).ok_or_else(|| format!("`${name}` is not bound"))?;
                field(base, path).ok_or_else(|| format!("`{s}`: no `{path}` in {}", short(base)))?
            }
            None => v.clone(),
        },
        Value::Array(a) => Value::Array(a.iter().map(|x| resolve(x, env)).collect::<std::result::Result<_, _>>()?),
        Value::Object(m) => Value::Object(m.iter().map(|(k, x)| Ok((k.clone(), resolve(x, env)?))).collect::<std::result::Result<_, String>>()?),
        _ => v.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refs_parse_and_resolve() {
        assert_eq!(parse_ref("$title"), Some(("title", "")));
        assert_eq!(parse_ref("$m.items[0]"), Some(("m", ".items[0]")));
        assert_eq!(parse_ref("$fx.applied.0.index"), Some(("fx", ".applied.0.index")));
        for plain in ["$$EDITOR", "$100s", "EDITOR", "$", "$a.", "$a[x]", "$a b"] {
            assert_eq!(parse_ref(plain), None, "{plain}");
        }
        let mut env = Map::new();
        env.insert("m".into(), json!({"items": [7, 8]}));
        env.insert("t".into(), json!(14));
        let got = resolve(&json!({"a": "$t", "b": ["$m.items[1]", "$$x", "$100s"]}), &env).unwrap();
        assert_eq!(got, json!({"a": 14, "b": [8, "$x", "$100s"]}));
        assert!(resolve(&json!("$nope"), &env).is_err());
        assert!(resolve(&json!("$m.items[5]"), &env).is_err());
    }
}
