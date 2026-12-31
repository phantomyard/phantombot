# Behaviour list

What the new chat app (issue #1283) must keep from the old one: every bug fix and
every behaviour people rely on, written as plain rules with a test for each.

- One file per part of the app, one `###` entry per behaviour.
- `sync-format.md` is no list of behaviour: it says what today's app stores on the relays.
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
| `CODE` | read in the old app's code; no pull request, issue or test is about it |
| `NEW` | agreed for the new app in issue #1283; the old app has nothing like it |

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
5. **The old app's faults do not come along.** For a bug, write the entry as it
   should work, with a test for that, and add a line `- Old app: what goes wrong
   there`. Such a test is expected to fail on the old app. Workarounds, slow paths
   and leftovers get no entry; write down only what they did for the person.
6. **Question** is only for a real choice: more than one sensible behaviour, or
   something people would notice losing. Those go to the principal.
7. Menus and settings do not have to stay as they were. Record what each setting
   does and whether it is still needed, not where it sat. The new layout follows
   "Simpler settings" in issue #1283.

Readers do not build the part they read. Builders work from these files and do
not open the old code.

## Entry format

    ### DEL-001 Short rule
    The behaviour, in one to four sentences.
    - Bug: what went wrong without it
    - Test: how to prove it
    - Sources: P520, I173, T:phantomchat/delete-is-final
