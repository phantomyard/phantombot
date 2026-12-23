//! What a turn's system prompt gains from the machine it runs on: project
//! instructions, skills, the model's name and the working directory (pi's
//! `system-prompt.ts`, `resource-loader.ts` and `skills.ts`).
//!
//! Skills come from the user's own folders only. A project's skills need the
//! user's trust, which a turn without a screen cannot ask for.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

const PROJECT_FILES: [&str; 5] = [
    "AGENTS.override.md",
    "AGENTS.md",
    "AGENTS.MD",
    "CLAUDE.md",
    "CLAUDE.MD",
];

pub struct Context<'a> {
    pub model: &'a str,
    pub provider: &'a str,
    pub cwd: &'a Path,
    /// The persona's own agent folder: its instructions and skills.
    pub agent_dir: Option<&'a Path>,
    pub home: Option<&'a Path>,
    /// Can the model open a skill's file?
    pub can_read: bool,
}

/// `system` with every section that applies.
pub fn extend(system: &str, ctx: &Context<'_>) -> String {
    let mut sections = vec![system.to_string()];
    let files = project_files(ctx.cwd, ctx.agent_dir);
    if !files.is_empty() {
        let mut parts = vec!["Project-specific instructions and guidelines:".to_string()];
        parts.extend(files.iter().map(|(path, content)| {
            format!(
                "<project_instructions path=\"{}\">\n{content}\n</project_instructions>",
                path.display()
            )
        }));
        sections.push(section("project_context", &parts.join("\n\n")));
    }
    if ctx.can_read {
        let skills = skills(ctx.agent_dir, ctx.home);
        if !skills.is_empty() {
            sections.push(section("skills", &skills_text(&skills)));
        }
    }
    sections.push(section(
        "model",
        &format!(
            "You are powered by the model {} (provider: {}).",
            ctx.model, ctx.provider
        ),
    ));
    sections.push(section(
        "cwd",
        &ctx.cwd.to_string_lossy().replace('\\', "/"),
    ));
    sections.join("\n\n")
}

fn section(name: &str, content: &str) -> String {
    format!("<{name}>\n{content}\n</{name}>")
}

/// The agent folder's file, then one per folder from the root down to `cwd`.
fn project_files(cwd: &Path, agent_dir: Option<&Path>) -> Vec<(PathBuf, String)> {
    let shadowed = shadowed_file(cwd);
    let mut seen = HashSet::new();
    let mut dirs: Vec<&Path> = cwd.ancestors().collect();
    dirs.reverse();
    agent_dir
        .into_iter()
        .chain(dirs)
        .filter_map(project_file)
        .filter(|(path, _)| {
            let place = path
                .parent()
                .zip(path.file_name())
                .map(|(dir, name)| real(dir).join(name));
            place != shadowed || shadowed.is_none()
        })
        .filter(|(path, _)| seen.insert(real(path)))
        .collect()
}

fn project_file(dir: &Path) -> Option<(PathBuf, String)> {
    PROJECT_FILES.iter().find_map(|name| {
        let path = dir.join(name);
        if !path.is_file() {
            return None;
        }
        match std::fs::read(&path) {
            Ok(bytes) => {
                let text = String::from_utf8_lossy(&bytes);
                let text = text.strip_prefix('\u{FEFF}').unwrap_or(&text).to_string();
                Some((path, text))
            }
            Err(e) => {
                eprintln!("Warning: Could not read {}: {e}", path.display());
                None
            }
        }
    })
}

fn real(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// A git worktree nested in its main checkout has its own copy of the main
/// checkout's file. The main one is then left out, not read twice.
fn shadowed_file(cwd: &Path) -> Option<PathBuf> {
    let root = cwd.ancestors().find(|dir| dir.join(".git").exists())?;
    let link = std::fs::read_to_string(root.join(".git")).ok()?;
    let git_dir = root.join(link.trim().strip_prefix("gitdir:")?.trim());
    let common = std::fs::read_to_string(git_dir.join("commondir")).ok()?;
    let common = real(&git_dir.join(common.trim()));
    let main = common.parent()?;
    let root = real(root);
    if root == main || !root.starts_with(main) || real(&main.join(".git")) != common {
        return None;
    }
    let (own, _) = project_file(&root)?;
    Some(main.join(own.file_name()?))
}

#[derive(Debug, PartialEq)]
struct Skill {
    name: String,
    description: String,
    path: PathBuf,
}

fn skills(agent_dir: Option<&Path>, home: Option<&Path>) -> Vec<Skill> {
    let mut found = vec![];
    if let Some(dir) = agent_dir {
        find_skills(&dir.join("skills"), true, 0, &mut found);
    }
    if let Some(dir) = home {
        find_skills(&dir.join(".agents").join("skills"), false, 0, &mut found);
    }
    // The first of a name wins; a file reached twice counts once.
    let (mut names, mut files) = (HashSet::new(), HashSet::new());
    found.retain(|s| files.insert(real(&s.path)) && names.insert(s.name.clone()));
    found
}

/// A folder holding a `SKILL.md` is one skill. Any other is searched, and at
/// the top a loose `.md` with a description is a skill too.
fn find_skills(dir: &Path, loose: bool, depth: usize, out: &mut Vec<Skill>) {
    // Bounds a link that leads back up.
    if depth > 8 {
        return;
    }
    let own = dir.join("SKILL.md");
    if own.is_file() {
        out.extend(read_skill(&own));
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if name.starts_with('.') || name == "node_modules" {
            continue;
        }
        if path.is_dir() {
            find_skills(&path, false, depth + 1, out);
        } else if loose && name.ends_with(".md") {
            out.extend(read_skill(&path));
        }
    }
}

fn read_skill(path: &Path) -> Option<Skill> {
    let raw = std::fs::read_to_string(path).ok()?;
    let (front, _) = crate::memory::okf::split_frontmatter(&raw);
    if field(front, "disable-model-invocation").as_deref() == Some("true") {
        return None;
    }
    let folder = path.parent()?.file_name()?.to_string_lossy().into_owned();
    Some(Skill {
        name: field(front, "name").unwrap_or(folder),
        description: field(front, "description")?,
        path: path.to_path_buf(),
    })
}

/// One text value of a YAML header, on one line or many.
fn field(front: &str, key: &str) -> Option<String> {
    let mut lines = front.lines();
    let first = lines.find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))?;
    let mut first = first.trim();
    if first.starts_with(['|', '>']) {
        first = "";
    }
    let rest = lines
        .take_while(|l| l.trim().is_empty() || l.starts_with([' ', '\t']))
        .map(str::trim);
    let text = std::iter::once(first)
        .chain(rest)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let bare = ['"', '\'']
        .iter()
        .find_map(|q| text.strip_prefix(*q)?.strip_suffix(*q))
        .unwrap_or(&text);
    (!bare.is_empty()).then(|| bare.to_string())
}

fn skills_text(skills: &[Skill]) -> String {
    let mut lines = vec![
        "The following skills provide specialized instructions for specific tasks.".to_string(),
        "Use the read tool to load a skill's file when the task matches its description.".into(),
        "Resolve relative paths against the skill's directory (parent of SKILL.md). Use absolute paths in tool calls.".into(),
        String::new(),
        "<available_skills>".into(),
    ];
    for skill in skills {
        lines.extend([
            "  <skill>".to_string(),
            format!("    <name>{}</name>", escape(&skill.name)),
            format!(
                "    <description>{}</description>",
                escape(&skill.description)
            ),
            format!(
                "    <location>{}</location>",
                escape(&skill.path.to_string_lossy())
            ),
            "  </skill>".into(),
        ]);
    }
    lines.push("</available_skills>".into());
    lines.join("\n")
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn adds_instructions_from_the_agent_folder_and_every_parent() {
        let dir = tempfile::tempdir().unwrap();
        let (agent, cwd) = (dir.path().join("agent"), dir.path().join("a/b"));
        write(&agent.join("AGENTS.md"), "from agent");
        write(&dir.path().join("a/CLAUDE.md"), "from a");
        write(&cwd.join("AGENTS.md"), "from b");
        write(&cwd.join("CLAUDE.md"), "never read");
        let text = extend(
            "Be brief.",
            &Context {
                model: "m-1",
                provider: "openrouter",
                cwd: &cwd,
                agent_dir: Some(&agent),
                home: None,
                can_read: true,
            },
        );
        assert!(text.starts_with("Be brief.\n\n<project_context>\nProject-specific"));
        let at = |s: &str| text.find(s).unwrap_or_else(|| panic!("{s}: {text}"));
        assert!(at("from agent") < at("from a\n") && at("from a\n") < at("from b"));
        assert!(!text.contains("never read") && !text.contains("<skills>"));
        assert!(text.contains(
            "<model>\nYou are powered by the model m-1 (provider: openrouter).\n</model>"
        ));
        assert!(text.ends_with("/a/b\n</cwd>"));
    }

    #[test]
    fn a_nested_worktree_hides_the_main_checkouts_copy() {
        let dir = tempfile::tempdir().unwrap();
        let (main, tree) = (dir.path().join("main"), dir.path().join("main/trees/x"));
        write(&main.join("AGENTS.md"), "main copy");
        write(&tree.join("AGENTS.md"), "tree copy");
        write(&main.join(".git/worktrees/x/commondir"), "../..\n");
        let link = main.join(".git/worktrees/x");
        write(&tree.join(".git"), &format!("gitdir: {}\n", link.display()));
        let files = project_files(&tree, None);
        assert!(files.iter().any(|(_, text)| text == "tree copy"));
        assert!(!files.iter().any(|(_, text)| text == "main copy"));
    }

    #[test]
    fn lists_the_users_skills() {
        let dir = tempfile::tempdir().unwrap();
        let (agent, home) = (dir.path().join("agent"), dir.path().join("home"));
        write(
            &agent.join("skills/pdf/SKILL.md"),
            "---\nname: pdf\ndescription: >-\n  Read <PDF>\n  files\nlicense: x\n---\nbody",
        );
        // Part of the skill above, not another one.
        write(
            &agent.join("skills/pdf/sub/SKILL.md"),
            "---\ndescription: no\n---\n",
        );
        write(
            &agent.join("skills/loose.md"),
            "---\nname: loose\ndescription: 'One file'\n---\n",
        );
        write(
            &agent.join("skills/hidden/SKILL.md"),
            "---\ndescription: no\ndisable-model-invocation: true\n---\n",
        );
        write(&agent.join("skills/README.md"), "no header");
        write(
            &home.join(".agents/skills/group/mail/SKILL.md"),
            "---\ndescription: Send mail\n---\n",
        );
        // The name is taken.
        write(
            &home.join(".agents/skills/pdf/SKILL.md"),
            "---\ndescription: second\n---\n",
        );
        let got = skills(Some(&agent), Some(&home));
        let brief: Vec<_> = got
            .iter()
            .map(|s| (s.name.as_str(), s.description.as_str()))
            .collect();
        assert_eq!(
            brief,
            [
                ("loose", "One file"),
                ("pdf", "Read <PDF> files"),
                ("mail", "Send mail")
            ]
        );
        assert!(skills_text(&got).contains("<description>Read &lt;PDF&gt; files</description>"));
    }
}
