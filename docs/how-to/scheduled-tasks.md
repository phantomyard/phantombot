# Schedule work

Scheduled tasks live in SQLite, survive restarts, and keep a run history. Every
task has two positional arguments: the prompt to run and a short description.

```bash
# Run once, then delete the task
phantombot task add "Remind me to call Sam" "Call Sam" --in 30m

# Run repeatedly for a bounded period
phantombot task add "Check the release pipeline" "Release check" --every 1h --for 8h

# Inspect and cancel
phantombot task list
phantombot task log "$TASK_ID"
phantombot task cancel "$TASK_ID"
```

Use exactly one scheduling mode: `--in` or `--at` for one-off work, and
`--every` for recurring work. Recurring tasks can be bounded with `--until`,
`--count`, or `--for`. An unbounded recurring task continues until cancelled.

For cheap deterministic polling, use `--command`. The command runs without
waking a model and receives a minimal environment. Expose only explicitly
needed vault variables with repeated `--secret NAME` options. The command can
call `phantombot ask` when it detects agent work.

Every agent wake is read by the threat judge before the model sees it, the
same as any other request that did not come from you directly in chat. If the
judge holds a wake, that fire does nothing, you get the usual held-request
notification, and `phantombot task log` shows the run as `held`. See
[Security and trust](../concepts/security-and-trust.md).

An agent task you create with `--trusted` is the exception: its every fire runs
as a trusted turn — no threat judge, no sandbox, full host access — for
overnight autonomous work whose prompt is yours. Only a trusted turn or your own
shell can set the flag; a sandboxed turn, an untrusted turn and any `--command`
task are refused, so a poller can never turn an email into a trusted wake.

## Report a loop into a PhantomChat group

`--group <id|conversation>` binds a task to a PhantomChat group: every fire
posts its final reply into that group, as one plain message (an `@name` in it
wakes that phantom, as in any reply). This is how work that was
@mentioned to a phantom in a group keeps reporting there without the owner
having to write again.

```
# The typed tool (preferred inside a turn)
pbot_task {action:"add", description:"Rust port loop",
  prompt:"Do the next step from #861, then post a short card.",
  every:"10m", trusted:true, group:"$PHANTOMBOT_CONVERSATION"}
```

```bash
# The same task from a shell
phantombot task add "Rust port loop" "Do the next step from #861, then post a short card." \
  --every 10m --trusted --group "$PHANTOMBOT_CONVERSATION"

# Post by hand, outside a loop (trusted turns only)
pbot_group {action:"post", message:"status: on track"}
phantombot group post "status: on track" --group <id>
```

- The member list is the current roster the live listener keeps persisted on
  membership changes (adds and removes between turns take effect on the next
  fire), falling back to what the persona last saw on a turn in the group. A
  group it has never taken a turn in cannot be posted to.
- Each bound wake is told its destination group and the OpenUI card contract
  (the wake itself still runs in its own `tick:<id>` conversation, so
  cancellation and history stay isolated). A self-review fire posts nothing.
- One active task per persona and group: `--group` refuses a second one,
  naming the live task; pass `--replace` to cancel it and take over.
- The loop stops itself when the phantom is removed from the group or the
  group is no longer known to it (the task is deactivated and the reason is in
  `phantombot task log`). Cancel it yourself (`phantombot task cancel <id>`)
  when the work is done, or when the owner says stop.
- Like `--trusted`, `--group` is accepted only from a trusted turn or the
  owner's own shell — never from a sandboxed turn, an untrusted turn or a
  command task.
- A held or failed fire posts nothing.
- While a fire works, the group sees the phantom typing. See
  [Background runs show the typing dots](phantomchat-activity.md#background-runs-show-the-typing-dots).

In a session, long work is better kept as a job: it remembers its goal and your
answers and notices when it is stuck. See [Long jobs in a session](jobs.md).

## What a task wake can and cannot do

An agent wake (a task without `--command`) is an untrusted turn, so once the
judge passes it, it runs in the sandbox like any other untrusted turn. It has
network and the persona vault in its environment, so git, gh, curl and API work
behaves as usual. It can write only to its per-turn scratch dir
(`$PHANTOMBOT_SCRATCH`), which is deleted when the turn ends. It can read only a
small allowlist of host config paths, read-only (`~/.local/bin`, `~/.ssh/*.pub`,
tool logins under `~/.config`, `~/.gitconfig`, `~/.git-credentials`). It never
sees SSH private keys, the persona folder or the rest of `$HOME`, and it cannot
write anywhere under `$HOME`. Notify and memory capture/search still work through the
broker. See [Bounded security](../reference/bounded-security.md).

A `--trusted` wake has no sandbox: it writes `$HOME`, uses ssh and runs host
scripts like your own turn does. The judge is its only remaining guard, so put
`--trusted` on the prompt you wrote, never on anything a stranger can steer.

A sandboxed wake can cancel only its own originating task through the broker
(`phantombot task cancel <id>` or broker `task-cancel`). Command pollers pass a
short-lived authenticated capability to their `phantombot ask` children; it
expires when the command finishes or times out. Task IDs in prompts or ordinary
environment variables grant no authority, and other tasks and host stores stay
inaccessible.

A `--command` task is not sandboxed. `phantombot tick` runs the command as an
ordinary process of the host user, in the persona folder, with the minimal
environment plus any `--secret`s. Only a `phantombot ask` the script issues
becomes an untrusted (screened, sandboxed) turn.

| Needs to... | Use |
|---|---|
| Read the web or APIs, reason, notify, capture memory | agent task |
| Write files under `$HOME`, use `ssh`, run host scripts | `--command` task |
| Both | `--command` wrapper: the script calls `phantombot ask`, takes the reply text from stdout, and does the host-side writes or ssh itself |

```bash
#!/bin/sh
# daily-report.sh - the model writes the text, the script writes the file
set -e
out="$HOME/notes/reports/$(date +%F).md"
phantombot ask "Summarise yesterday's releases as markdown" > "$out.tmp"
mv "$out.tmp" "$out"
```

```bash
phantombot task add "Daily release report" "Daily report" \
  --every 1d --command "$HOME/bin/daily-report.sh"
```

Tasks created before the sandbox became the default (#785, v1.1.492) keep their
schedule. An agent task that writes outside scratch or uses ssh now fails at its
next fire; move that work into a `--command` script as above.

Tasks run silently by default. Use `phantombot notify` only when the owner
asked to be interrupted or something material happened. Run `phantombot task
selftest` to verify the scheduler end to end.
