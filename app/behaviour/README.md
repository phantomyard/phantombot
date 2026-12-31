# Behaviour list

What the new chat app (issue #1283) must keep from the old one: every bug fix and
every behaviour people rely on, written as plain rules with a test for each.

- One file per part of the app, one `###` entry per behaviour.
- `sources.tsv` lists everything that was searched. Each source is named by at
  least one entry, or has a reason why it needs none.
- `python3 app/behaviour/check.py` checks this. Add `--open` to see what is left
  and `--final` to fail while anything is.

| Source id | What it is |
|---|---|
| `P12` | commit with pull request 12 in `phantomyard/phantomchat` |
| `I12` | issue 12 there |
| `C1a2b3c4` | changelog line from before 2026-06-13, when that repo's history starts |
| `T:path` | existing test file, under `src/tests/` |
| `R:section-n` | written rule: `agents` is AGENTS.md, the rest is docs/CLAUDE-RULES.md |
| `F:1a2b3c4d` | bug found by the random tester |
| `D:NAME` | a document in `docs/` |

## Rules for readers (who write this)

1. Describe what a person or another device sees. No code, no style sheets, no
   assets, and no names of functions or files from the old app in an entry.
   Test paths belong in the Sources line only.
2. **Check today's old code before writing a rule.** Pull request texts and old
   documents go out of date: some fixes were changed again during review or later.
   If sources disagree, the code that ships now decides, and the entry says so.
3. A rule that only served the fake Telegram server gets no entry of its own.
   Write down what it protected, as seen by the person.
4. An old source may only get a "no entry needed" reason if it cannot matter to
   the new app: Electron, build, release, test tooling, removed features.
5. Something that looks wrong or half finished in the old app is marked
   **Question** and goes to the principal. Don't fix it silently, and don't copy it.

Readers do not build the part they read. Builders work from these files and do
not open the old code.

## Entry format

    ### DEL-001 Short rule
    The behaviour, in one to four sentences.
    - Bug: what went wrong without it
    - Test: how to prove it
    - Sources: P520, I173, T:phantomchat/delete-is-final
