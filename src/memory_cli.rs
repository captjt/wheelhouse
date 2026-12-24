//! `wh recall`, `wh remember`, `wh forget` and `wh memory`: the CLI side of
//! `crate::memory`. Each names the pane it runs in (an agent's makes the
//! write the agent's) and the folder it runs in (its repo, unless --repo).

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::Path;

use crate::MemoryCmd;
use crate::client;

fn here() -> (Option<String>, Option<String>) {
    (crate::runtime::pane_from_env(), std::env::current_dir().ok().map(|d| d.display().to_string()))
}

pub fn recall(words: Vec<String>, id: Option<String>, repo: Option<String>, limit: usize, all: bool, as_json: bool) -> Result<()> {
    let query = words.join(" ");
    if id.is_none() && query.trim().is_empty() {
        bail!("recall what? `wh recall \"a few words\"`, or `wh recall --id ID`");
    }
    let (block, cwd) = here();
    if client::run_token().is_some() {
        // A remote run's pane: its run's control plane can't see this
        // folder, so the repo is read here.
        let repo = repo.or_else(|| cwd.as_deref().and_then(|c| crate::memory::repo_of_dir(std::path::Path::new(c))));
        let v = client::agent_json(
            "POST",
            "recall",
            Some(&json!({ "query": query, "id": id, "repo": repo, "limit": limit, "all": all, "mode": std::env::var("WH_MEMORY_MODE").ok() })),
        )?;
        if as_json {
            println!("{}", serde_json::to_string_pretty(&v)?);
        } else {
            print!("{}", v["text"].as_str().unwrap_or_default());
        }
        return Ok(());
    }
    let v = client::json(
        "POST",
        "/api/memory/recall",
        Some(&json!({ "query": query, "id": id, "repo": repo, "cwd": cwd, "limit": limit, "all": all, "block": block, "mode": std::env::var("WH_MEMORY_MODE").ok() })),
    )?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&v)?);
    } else {
        print!("{}", v["text"].as_str().unwrap_or_default());
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn remember(
    text: String,
    subject: Option<String>,
    summary: Option<String>,
    typ: Option<String>,
    cites: Vec<String>,
    taint: Vec<String>,
    replaces: Option<String>,
    aka: Option<String>,
    repo: Option<String>,
) -> Result<()> {
    let text = body_of(text, std::io::stdin().lock())?;
    let (block, cwd) = here();
    if client::run_token().is_some() {
        // A remote run's pane: a proposal on its run's control plane, the
        // repo read here.
        let repo = repo.or_else(|| cwd.as_deref().and_then(|c| crate::memory::repo_of_dir(std::path::Path::new(c)))).unwrap_or_default();
        let v = client::agent_json(
            "POST",
            "memory",
            Some(&json!({ "body": text, "subject": subject, "summary": summary, "type": typ, "cites": cites, "taint": taint, "replaces": replaces, "aka": aka, "repo": repo })),
        )?;
        println!("{}", said(&v));
        return Ok(());
    }
    let v = client::json(
        "POST",
        "/api/memory",
        Some(
            &json!({ "body": text, "subject": subject, "summary": summary, "type": typ, "cites": cites, "taint": taint, "replaces": replaces, "aka": aka, "repo": repo.unwrap_or_default(), "cwd": cwd, "block": block }),
        ),
    )?;
    println!("{}", said(&v));
    Ok(())
}

/// A memory's text: as given, or with `-` read from `input` (stdin), as
/// `wh reply -` and `wh intent D-N -` do. Never a literal dash, nothing
/// but blanks, or more than a memory holds (read no further than that).
fn body_of(text: String, input: impl std::io::Read) -> Result<String> {
    if text != "-" {
        return Ok(text);
    }
    let max = crate::memory::MAX_BODY;
    let mut b = Vec::new();
    std::io::Read::read_to_end(&mut input.take(max as u64 + 1), &mut b).context("reading the memory from stdin")?;
    anyhow::ensure!(b.len() <= max, "the memory on stdin is over the {} KiB a memory holds", max / 1024);
    let s = String::from_utf8(b).map_err(|_| anyhow::anyhow!("the memory on stdin isn't UTF-8 text"))?;
    anyhow::ensure!(!s.trim().is_empty(), "no memory on stdin: give its text, or pipe it in with -");
    Ok(s)
}

pub fn forget(id: String, why: Option<String>) -> Result<()> {
    let (block, cwd) = here();
    let v = if client::run_token().is_some() {
        let repo = cwd.as_deref().and_then(|c| crate::memory::repo_of_dir(Path::new(c)));
        client::agent_json("POST", "memory/forget", Some(&json!({ "id": id, "why": why, "repo": repo })))?
    } else {
        client::json("POST", "/api/memory/forget", Some(&json!({ "id": id, "why": why, "block": block })))?
    };
    println!("Forgot {}: it stays on the record, and isn't handed out again.", crate::memory::short(v["id"].as_str().unwrap_or_default()));
    Ok(())
}

/// One line on what a write did.
fn said(v: &Value) -> String {
    let id = crate::memory::short(v["id"].as_str().unwrap_or_default()).to_string();
    match v["did"].as_str() {
        Some("unchanged") => format!("Already remembered: {id}"),
        Some("superseded") => format!("Remembered {id}, replacing {}{}", crate::memory::short(v["replaces"].as_str().unwrap_or_default()), tier(v)),
        Some("accepted") => format!("Accepted: {id} (replaces {})", crate::memory::short(v["replaces"].as_str().unwrap_or_default())),
        _ => format!("Remembered {id} on {}{}", v["docket"].as_str().unwrap_or("?"), tier(v)),
    }
}

fn tier(v: &Value) -> &'static str {
    match v["tier"].as_str() {
        Some("agent") => ". It's an agent's note: later sessions get it now, labelled as the agent's.",
        Some("proposed") => ". It changes a memory a person wrote, so it waits for a person to accept it (`wh memory accept ID`).",
        Some("quarantined") => ". It was written after reading untrusted input: it's held until a person accepts it.",
        _ => "",
    }
}

pub fn run(cmd: MemoryCmd) -> Result<()> {
    match cmd {
        MemoryCmd::List { repo, all, json: as_json } => list(repo, all, as_json),
        MemoryCmd::Accept { id } => {
            let (block, _) = here();
            let v = client::json("POST", "/api/memory/accept", Some(&json!({ "id": id, "block": block })))?;
            println!("{}", said(&v));
            Ok(())
        }
        MemoryCmd::Keep { id } => {
            let (block, _) = here();
            let v = client::json("POST", "/api/memory/keep", Some(&json!({ "id": id, "block": block })))?;
            let id = crate::memory::short(v["id"].as_str().unwrap_or_default()).to_string();
            match v["settled"].as_array().map(Vec::len) {
                Some(n) if v["did"] == "kept" => {
                    println!("Kept {id}: {n} other version{} or forget{} set aside, on this Mac's memory docket.", if n == 1 { "" } else { "s" }, if n == 1 { "" } else { "s" })
                }
                _ => println!("{id} isn't in a conflict: nothing to settle."),
            }
            Ok(())
        }
        MemoryCmd::Import { dir, repo, dry_run } => import(&dir, repo, dry_run),
        MemoryCmd::Stats { json: as_json } => stats(as_json),
        MemoryCmd::Model => crate::memory_find::fetch(),
        MemoryCmd::Key => crate::memory_find::setup_key(),
    }
}

fn list(repo: Option<String>, all: bool, as_json: bool) -> Result<()> {
    let (_, cwd) = here();
    let mut q = vec![format!("all={all}")];
    if let Some(r) = &repo {
        q.push(format!("repo={}", crate::enc(r)));
    }
    if let Some(c) = &cwd {
        q.push(format!("cwd={}", crate::enc(c)));
    }
    let v = client::json("GET", &format!("/api/memory?{}", q.join("&")), None)?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    let mems = v["memories"].as_array().cloned().unwrap_or_default();
    println!("{}: {} memories", v["repo"].as_str().unwrap_or("?"), mems.len());
    for m in mems {
        let tier = match m["tier"].as_str() {
            Some("accepted") => "",
            Some(t) => t,
            None => "",
        };
        println!(
            "  {}  {:<10} {}{}",
            crate::memory::short(m["id"].as_str().unwrap_or_default()),
            m["type"].as_str().unwrap_or(""),
            m["subject"].as_str().unwrap_or(""),
            if tier.is_empty() { String::new() } else { format!("  ({tier})") }
        );
    }
    Ok(())
}

/// A Claude Code memory file read: its frontmatter's fields and its body.
#[derive(Debug, PartialEq)]
pub struct MemoryFile {
    pub name: Option<String>,
    pub description: Option<String>,
    pub typ: Option<String>,
    pub body: String,
}

/// Read a memory file: YAML-ish frontmatter between `---` lines (name,
/// description, type at any depth), then the body.
pub fn parse_file(raw: &str) -> MemoryFile {
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let (front, body) = match raw.strip_prefix("---\n").or_else(|| raw.strip_prefix("---\r\n")) {
        Some(rest) => match rest.find("\n---") {
            Some(i) => (&rest[..i], rest[i + 4..].trim_start_matches(['-', '\r']).trim_start_matches('\n')),
            None => ("", raw),
        },
        None => ("", raw),
    };
    let field = |key: &str| {
        front.lines().find_map(|l| {
            let (k, v) = l.trim().split_once(':')?;
            (k.trim() == key).then(|| scalar(v.trim())).filter(|v| !v.is_empty())
        })
    };
    MemoryFile { name: field("name"), description: field("description"), typ: field("type").map(|t| t.to_ascii_lowercase()), body: body.trim().to_string() }
}

/// A YAML scalar's text: a double-quoted one with its escapes read
/// (`\"`, `\\`, `\n`, `\t`), a single-quoted one with `''` as `'`, else as written.
fn scalar(v: &str) -> String {
    if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
        let mut out = String::new();
        let mut it = v[1..v.len() - 1].chars();
        while let Some(c) = it.next() {
            if c != '\\' {
                out.push(c);
                continue;
            }
            match it.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some(o) => out.push(o),
                None => out.push('\\'),
            }
        }
        return out.trim().to_string();
    }
    if v.len() >= 2 && v.starts_with('\'') && v.ends_with('\'') {
        return v[1..v.len() - 1].replace("''", "'").trim().to_string();
    }
    v.to_string()
}

/// Whether a file is an index of others: mostly link lines.
pub fn is_index(body: &str) -> bool {
    let lines: Vec<&str> = body.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).collect();
    let links = lines.iter().filter(|l| l.contains("[[") || l.starts_with("- [") || l.starts_with("* [")).count();
    lines.len() >= 3 && links * 10 >= lines.len() * 6
}

fn cut(s: &str, max: usize) -> String {
    if s.chars().count() <= max { s.to_string() } else { format!("{}…", s.chars().take(max - 1).collect::<String>().trim_end()) }
}

fn import(dir: &Path, repo: Option<String>, dry_run: bool) -> Result<()> {
    let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file() && p.extension().is_some_and(|e| e == "md") && p.file_name().is_some_and(|n| n != "MEMORY.md"))
        .collect();
    files.sort();
    if !dry_run {
        // One clear error when the hub's down, not one per file.
        client::json("GET", "/api/status", None)?;
    }
    let (block, cwd) = here();
    let (mut kept, mut same, mut replaced, mut indexes, mut refused) = (0, 0, 0, 0, Vec::new());
    for f in &files {
        let name = f.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_string();
        let raw = match std::fs::read_to_string(f) {
            Ok(r) => r,
            Err(e) => {
                refused.push(format!("{name}: {e}"));
                continue;
            }
        };
        let m = parse_file(&raw);
        if m.body.is_empty() {
            refused.push(format!("{name}: no body"));
            continue;
        }
        if is_index(&m.body) {
            indexes += 1;
            continue;
        }
        if m.body.len() > crate::memory::MAX_BODY {
            refused.push(format!("{name}: {} KiB, over the {} KiB a memory holds", m.body.len() / 1024, crate::memory::MAX_BODY / 1024));
            continue;
        }
        let typ = m.typ.filter(|t| crate::memory::TYPES.contains(&t.as_str())).unwrap_or_else(|| "reference".into());
        let subject = cut(m.name.as_deref().unwrap_or(name.trim_end_matches(".md")), 200);
        if dry_run {
            // The hub's own check, here: a dry run never reaches the hub.
            let data = json!({ "subject": subject, "summary": m.description });
            if let Some(what) = crate::team::shared::secret_in(Some(&m.body), &data) {
                refused.push(format!("{name}: it looks like it holds {what}"));
                continue;
            }
            println!("  {typ:<10} {subject}  ({} chars)", m.body.chars().count());
            kept += 1;
            continue;
        }
        let sha = format!("{:x}", Sha256::digest(raw.as_bytes()));
        let body = json!({
            "repo": repo.clone().unwrap_or_default(), "body": m.body, "subject": subject,
            "summary": m.description.map(|d| cut(&d, 500)), "type": typ,
            "source": { "file": name, "sha256": sha }, "cwd": cwd, "block": block,
        });
        match client::json("POST", "/api/memory", Some(&body)) {
            Ok(v) => match v["did"].as_str() {
                Some("unchanged") => same += 1,
                Some("superseded") => replaced += 1,
                _ => kept += 1,
            },
            Err(e) => refused.push(format!("{name}: {e:#}")),
        }
    }
    let verb = if dry_run { "would keep" } else { "kept" };
    println!("{} files: {verb} {kept}, {replaced} replaced earlier versions, {same} unchanged, {indexes} index files left out, {} refused", files.len(), refused.len());
    for r in &refused {
        println!("  refused {r}");
    }
    Ok(())
}

fn stats(as_json: bool) -> Result<()> {
    let v = client::json("GET", "/api/memory/stats", None)?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    // Tokens are estimated here. Memory as handed out (markdown, ids, code)
    // measured about 2.4 characters a token in real sessions (D-332's eval);
    // the eval itself reads exact counts from the agents' own usage.
    let tok = |c: i64| (c as f64 / 2.4).round() as i64;
    println!("What each repo holds (live; tokens ≈ chars ÷ 2.4):");
    for r in v["repos"].as_array().into_iter().flatten() {
        println!(
            "  {:<28} {:>4} a person's, {:>3} agents', {:>3} waiting, {:>3} replaced · everything ≈ {} tokens, a line each ≈ {}",
            r["repo"].as_str().unwrap_or("?"),
            r["accepted"],
            r["agent"],
            r["pending"],
            r["replaced"],
            tok(r["body_chars"].as_i64().unwrap_or(0)),
            tok(r["index_chars"].as_i64().unwrap_or(0))
        );
    }
    println!("What the hub has handed agents:");
    for h in v["handed"].as_array().into_iter().flatten() {
        println!(
            "  {:<17} {:<7} {:>5}× · mean ≈ {} tokens, max ≈ {}",
            h["event"].as_str().unwrap_or("?"),
            h["mode"].as_str().unwrap_or("?"),
            h["times"],
            tok(h["mean_chars"].as_i64().unwrap_or(0)),
            tok(h["max_chars"].as_i64().unwrap_or(0))
        );
    }
    let f = &v["find"];
    if f.is_object() {
        let embedding =
            if f["embedding"] == true { format!("by meaning too ({})", f["model"].as_str().unwrap_or("?")) } else { "by keywords alone (`wh memory model` adds meaning)".into() };
        let llm = match f["llm"].as_str() {
            Some("api") => "the API picks from a shortlist".to_string(),
            Some("claude") => "your Claude Code picks from a shortlist".to_string(),
            _ => "the shortlist's top goes (no model to pick: `wh memory key`, or WH_MEMORY_LLM=claude)".to_string(),
        };
        println!("How a prompt's memory is found: {embedding}; {llm}.");
        println!("  {} of {} live memories have a vector, {} other words.", f["vectors"], f["live"], f["with_other_words"]);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dash_reads_the_memory_from_stdin() {
        let none = std::io::empty();
        assert_eq!(body_of("Sign in CI.".into(), none).unwrap(), "Sign in CI.");
        assert_eq!(body_of("-".into(), "Sign in CI, from a tag.\n".as_bytes()).unwrap(), "Sign in CI, from a tag.\n");
        for blank in ["", "  \n\t\n"] {
            let e = body_of("-".into(), blank.as_bytes()).unwrap_err().to_string();
            assert!(e.contains("no memory on stdin"), "{e}");
        }
        let big = "x".repeat(crate::memory::MAX_BODY + 1);
        assert!(body_of("-".into(), big.as_bytes()).unwrap_err().to_string().contains("over the"));
        assert_eq!(body_of("-".into(), "x".repeat(crate::memory::MAX_BODY).as_bytes()).unwrap().len(), crate::memory::MAX_BODY);
        assert!(body_of("-".into(), &[0xff, 0xfe][..]).unwrap_err().to_string().contains("UTF-8"));
    }

    #[test]
    fn a_claude_code_memory_file_reads() {
        let raw = "---\nname: release-signing\ndescription: \"How releases are signed\"\nmetadata:\n  type: feedback\n  originSessionId: x\n---\n\nSign in CI.\n\n**Why:** keys.\n";
        assert_eq!(
            parse_file(raw),
            MemoryFile {
                name: Some("release-signing".into()),
                description: Some("How releases are signed".into()),
                typ: Some("feedback".into()),
                body: "Sign in CI.\n\n**Why:** keys.".into()
            }
        );
        // No frontmatter, or one that never closes: it's all body.
        assert_eq!(parse_file("Just a note.").body, "Just a note.");
        // YAML's quoting, read: escapes in double quotes, '' in single.
        let q = parse_file("---\nname: \"say \\\"Test\\\" twice\"\ndescription: 'it''s fine'\ntype: \"project\"\n---\nBody");
        assert_eq!((q.name.as_deref(), q.description.as_deref(), q.typ.as_deref()), (Some("say \"Test\" twice"), Some("it's fine"), Some("project")));
        assert_eq!(scalar("\"half"), "\"half", "one quote isn't quoting");
        assert_eq!(parse_file("---\nname: x\nno end").body, "---\nname: x\nno end");
        assert_eq!(parse_file("\u{feff}---\r\nname: y\r\n---\r\nBody").name.as_deref(), Some("y"));
    }

    #[test]
    fn index_files_are_told_from_memories() {
        assert!(is_index("# Hub\n\n- [[a]] one\n- [[b]] two\n- [[c]] three\nChecked 2026-11-30"));
        assert!(is_index("- [A](a.md) — x\n- [B](b.md) — y\n- [C](c.md) — z"));
        assert!(!is_index("Releases are signed in CI.\nSee [[signing]].\nThe key lives in 1Password.\nRotate yearly."));
        assert!(!is_index("- [[a]]\n- [[b]]"), "too short to tell");
    }
}
