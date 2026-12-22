//! Persona-dir scaffolding: a port of `src/lib/personaScaffold.ts` (#861).
//!
//! Ensures every persona directory has the layout the memory system expects:
//!
//!   <personaDir>/
//!   ├── memory/          (daily journals; the five drawers are rows, not files)
//!   │   └── archive/
//!   └── kb/
//!       ├── Home.md
//!       ├── inbox/  concepts/  runbooks/  procedures/  decisions/
//!       ├── infra/  people/  projects/  postmortems/  templates/
//!       └── templates/{concept,runbook,decision,postmortem}.md
//!
//! Idempotent: running twice never overwrites existing files.

use std::fs;
use std::io;
use std::path::Path;

const KB_SUBDIRS: &[&str] = &[
    "inbox",
    "concepts",
    "runbooks",
    "procedures",
    "decisions",
    "infra",
    "people",
    "projects",
    "postmortems",
    "templates",
];

const MEMORY_SUBDIRS: &[&str] = &["archive"];

/// `ScaffoldResult`: files just created and files already present (relative to
/// the persona dir, slash-separated), in `seed_files` order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScaffoldResult {
    pub created: Vec<String>,
    pub skipped: Vec<String>,
}

/// `new Date().toISOString().slice(0, 10)` — the UTC calendar date.
pub fn today_utc() -> String {
    crate::js::iso(crate::js::now_ms())[..10].to_string()
}

/// `ensurePersonaScaffold(personaDir)`.
pub fn ensure_persona_scaffold(persona_dir: &Path) -> io::Result<ScaffoldResult> {
    ensure_persona_scaffold_at(persona_dir, &today_utc())
}

pub fn ensure_persona_scaffold_at(persona_dir: &Path, today: &str) -> io::Result<ScaffoldResult> {
    let mut created = Vec::new();
    let mut skipped = Vec::new();

    // Create memory/ tree
    fs::create_dir_all(persona_dir.join("memory"))?;
    for sub in MEMORY_SUBDIRS {
        fs::create_dir_all(persona_dir.join("memory").join(sub))?;
    }

    // Create kb/ tree
    fs::create_dir_all(persona_dir.join("kb"))?;
    for sub in KB_SUBDIRS {
        fs::create_dir_all(persona_dir.join("kb").join(sub))?;
    }

    // Stamp the seed files (idempotent).
    for (rel, body) in seed_files(today) {
        let full = persona_dir.join(rel);
        if full.exists() {
            skipped.push(rel.to_string());
            continue;
        }
        fs::write(&full, body)?;
        created.push(rel.to_string());
    }

    Ok(ScaffoldResult { created, skipped })
}

/// `seedFiles(today)`: the five seed files, in order.
pub fn seed_files(today: &str) -> Vec<(&'static str, String)> {
    vec![
        // The five drawers are NOT seeded as files. Since #417 they are rows in
        // `drawer_entries`, created on demand by the first entry filed.
        ("kb/Home.md", kb_home(today)),
        ("kb/templates/concept.md", concept_template().to_string()),
        ("kb/templates/runbook.md", runbook_template().to_string()),
        ("kb/templates/decision.md", decision_template().to_string()),
        (
            "kb/templates/postmortem.md",
            postmortem_template().to_string(),
        ),
    ]
}

fn kb_home(today: &str) -> String {
    format!(
        r##"---
type: index
title: Knowledge Base
description: Entry point and category map for this persona's private KB.
tags: [navigation]
aliases: [KB Home, Knowledge Base Index]
created: {today}
updated: {today}
---

# Home

Private to this persona. Atomic notes in Open Knowledge Format — one idea
per file, linked with [[wikilinks]] into a concept graph. Every note carries
YAML frontmatter: `type`, `title`, `description`, `tags`, `aliases`,
`created`, `updated`. See [[templates/]] for the skeletons.

## Categories

- [[concepts/]] — conceptual atoms (definitions, mental models)
- [[runbooks/]] — step-by-step ops procedures
- [[procedures/]] — repeatable workflows
- [[decisions/]] — choices with rationale
- [[infra/]] — infrastructure (hosts, services, configs)
- [[people/]] — contacts and relationships
- [[projects/]] — current work
- [[postmortems/]] — incident writeups
- [[inbox/]] — quick captures pending nightly filing
- [[templates/]] — note skeletons (concept, runbook, decision, postmortem)

## How to use the KB

- **Search before writing.** Run `phantombot memory search "topic"` first
  to avoid duplicating an existing note.
- **One idea per file.** Atomic notes are easier to link, search, and
  refactor than mega-notes.
- **Link every note.** `[[wikilinks]]` are the graph, and recall expands
  outward along it from a lexical match — an unlinked note is reachable only
  by exact wording. The nightly cycle adds links between newly-related notes.
- **Fill `description` and `aliases`.** Search weights frontmatter above
  body text, so aliases are what let a later query find a note using words
  you didn't happen to write.
- **Capture in inbox/.** If you're mid-task and have a half-thought,
  drop a one-liner into `inbox/`. The nightly cycle files or discards it.
"##
    )
}

fn concept_template() -> &'static str {
    r##"---
type: concept
title: <what this is>
description: <one sentence: the question this note answers>
tags: []
aliases: []
created: YYYY-MM-DD
updated: YYYY-MM-DD
---

# Title

One idea per note. Link related notes with [[wikilinks]].

## Why this exists


## Notes


## Related
- [[ ]]
"##
}

fn runbook_template() -> &'static str {
    r##"---
type: runbook
title: <the action this performs>
description: <one sentence: when you reach for this>
tags: [ops]
aliases: []
created: YYYY-MM-DD
updated: YYYY-MM-DD
---

# Runbook: <action>

## Trigger
What situation calls for this runbook.

## Prerequisites
- [ ] Access to X
- [ ] Knowledge of Y

## Steps
1.
2.
3.

## Verification
How you confirm it worked.

## Rollback
What to do if a step fails.

## Related
- [[ ]]
"##
}

fn decision_template() -> &'static str {
    r##"---
type: decision
title: <the choice made>
description: <one sentence: what was decided and why>
tags: []
aliases: []
created: YYYY-MM-DD
updated: YYYY-MM-DD
---

# Decision: <topic>

## Context
What forced this decision now.

## Options considered

### Option A


### Option B


## Decision
We chose X because Y.

## Trade-offs accepted


## Revisit when

"##
}

fn postmortem_template() -> &'static str {
    r##"---
type: postmortem
title: <the incident>
description: <one sentence: what broke and what fixed it>
tags: [incident]
aliases: []
created: YYYY-MM-DD
updated: YYYY-MM-DD
---

# Postmortem: <incident>

## Timeline


## Root cause


## Impact


## What went well


## What didn't


## Action items
- [ ]
"##
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "pbot-scaffold-{}-{}-{}-{}",
            std::process::id(),
            tag,
            n,
            crate::js::now_ms()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn creates_the_memory_and_kb_trees() {
        let dir = temp_dir("tree");
        let res = ensure_persona_scaffold_at(&dir, "2026-12-22").unwrap();

        for sub in MEMORY_SUBDIRS {
            assert!(dir.join("memory").join(sub).is_dir(), "memory/{sub}");
        }
        for sub in KB_SUBDIRS {
            assert!(dir.join("kb").join(sub).is_dir(), "kb/{sub}");
        }
        assert_eq!(
            res.created,
            vec![
                "kb/Home.md",
                "kb/templates/concept.md",
                "kb/templates/runbook.md",
                "kb/templates/decision.md",
                "kb/templates/postmortem.md"
            ]
        );
        assert!(res.skipped.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn is_idempotent_and_keeps_existing_files() {
        let dir = temp_dir("idem");
        ensure_persona_scaffold_at(&dir, "2026-12-22").unwrap();
        fs::write(dir.join("kb/Home.md"), "hand edited\n").unwrap();

        let res = ensure_persona_scaffold_at(&dir, "2026-12-23").unwrap();
        assert!(res.created.is_empty());
        assert_eq!(res.skipped.len(), 5);
        assert_eq!(
            fs::read_to_string(dir.join("kb/Home.md")).unwrap(),
            "hand edited\n"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stamps_today_into_the_kb_home_frontmatter() {
        let dir = temp_dir("date");
        ensure_persona_scaffold_at(&dir, "2026-12-22").unwrap();
        let home = fs::read_to_string(dir.join("kb/Home.md")).unwrap();
        let head: String = home.lines().take(10).collect::<Vec<_>>().join("\n");
        assert!(head.contains("type: index"));
        assert!(head.contains("created: 2026-12-22"));
        assert!(head.contains("updated: 2026-12-22"));
        assert!(!head.contains("${today}"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn today_is_the_utc_date() {
        let today = today_utc();
        assert_eq!(today.len(), 10);
        assert_eq!(&today[4..5], "-");
        assert_eq!(&today[7..8], "-");
        assert!(today[..4].chars().all(|c| c.is_ascii_digit()));
    }

    #[test]
    fn templates_are_stamped_verbatim() {
        let dir = temp_dir("templates");
        ensure_persona_scaffold_at(&dir, "2026-12-22").unwrap();
        let concept = fs::read_to_string(dir.join("kb/templates/concept.md")).unwrap();
        assert!(concept.starts_with("---\ntype: concept\n"));
        assert!(concept.ends_with("## Related\n- [[ ]]\n"));
        let runbook = fs::read_to_string(dir.join("kb/templates/runbook.md")).unwrap();
        assert!(runbook.contains("type: runbook"));
        assert!(runbook.contains("## Rollback"));
        let decision = fs::read_to_string(dir.join("kb/templates/decision.md")).unwrap();
        assert!(decision.contains("type: decision"));
        assert!(decision.ends_with("## Revisit when\n\n"));
        let postmortem = fs::read_to_string(dir.join("kb/templates/postmortem.md")).unwrap();
        assert!(postmortem.contains("type: postmortem"));
        assert!(postmortem.ends_with("## Action items\n- [ ]\n"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn existing_file_in_place_of_a_directory_is_reported_as_io_error() {
        let dir = temp_dir("err");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("kb"), "not a dir\n").unwrap();
        let err = ensure_persona_scaffold_at(&dir, "2026-12-22").unwrap_err();
        assert!(!err.to_string().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
