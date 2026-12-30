# Long jobs in a session

A job is a long stretch of work a phantom does on its own: hours or days, on any
kind of work. It keeps its goal, its steps and your answers on disk, so it goes
on after a restart or an update. Jobs exist only in PhantomChat sessions; groups
and DMs stay ad hoc.

## How it goes

1. You talk. The phantom works the goal out from the chat; a new session never
   opens with something to approve.
2. When a long stretch alone is coming, it shows one short goal card. If you
   already said to go ahead ("work on this tonight"), it starts at once and the
   card is for information.
3. It works in runs, and the session shows it typing while one is going. Each run reads the job as it stands now, so a goal that
   changed halfway is what the next run works on.
4. Before it goes back to sleep it signs off in the session: what got done,
   what is next, when it wakes, and what it needs from you. A run that found
   nothing changed posts nothing.
5. It is done only with proof, and with no open step or question left.

## Your decisions

When a decision is yours, the phantom puts it on a card with buttons and carries
on with the steps that do not depend on it. The runtime records your press with
the job:

- The first answer counts. A second press, a card that is out of date, and a
  press by anybody else change nothing.
- No answer is never a yes.
- When the facts behind an answer change (another amount, a newer version), the
  answer lapses and you are asked again.

You can also answer in words, or allow something in advance for that job only.
The record tells the phantom what you decided. It does not technically block an
action: a job runs with full access, like your own turns.

## When something goes wrong

| What happens | What you see |
|---|---|
| A run is cut off (reboot, crash) | One line in the session, and the job goes on, or sleeps until the time it had planned |
| The final card never arrived | One line that the job is done, repeated until it gets through |
| Runs keep failing | One line; the breaks between attempts grow to an hour |
| Three runs without progress | One line, and the phantom must try another way |
| Six runs without progress | The job pauses and tells you |
| Its scheduled task is cancelled | The job is paused, not lost |

## From a terminal

```bash
phantombot job list          # --all includes finished jobs
phantombot job show 3        # goal, steps, decisions, history
phantombot job pause 3
phantombot job resume 3
phantombot job stop 3
```

A job is woken by an ordinary scheduled task, so `phantombot task list` shows it
too. See [Schedule work](scheduled-tasks.md).
