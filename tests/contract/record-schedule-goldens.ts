// R2: records the TypeScript schedule parser (src/lib/scheduleParser.ts) for
// fixed inputs so the Rust port (app/engine/src/schedule.rs) is tested byte
// for byte. TS test tooling: deleted with TypeScript at R9; the goldens stay.
// Run: TZ=Europe/Amsterdam bun tests/contract/record-schedule-goldens.ts
import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { parseAt, parseDuration, parseEvery } from "../../src/lib/scheduleParser.ts";

const out = process.env.SCHEDULE_GOLDENS_OUT ?? "app/engine/tests/fixtures/schedule";

const durations = [
  "30s", "10m", "5h", "2d", "1w", "10M", " 10m ", "1m", "0m", "0s", "not a duration",
  "10", "m10", "10 m", "10x", "-5m", "1.5h", "", "  ", "100000w",
];

const durCases = durations.map((raw) => {
  const r = parseDuration(raw);
  return r.ok ? { raw, ok: true, ms: r.ms, label: r.label } : { raw, ok: false, error: r.error };
});

const everys = [
  "30s", "1m", "5m", "30m", "59m", "1h", "2h", "6h", "24h", "23h", "1d", "2d", "14d",
  "6d", "7d", "1w", "2w", "3w", "0m", "bad", "90s", "45m", "13h", "30d", "8d", "15d",
];

const everyCases = everys.map((raw) => {
  const r = parseEvery(raw);
  return r.ok ? { raw, ok: true, cron: r.cron } : { raw, ok: false, error: r.error };
});

const ats = [
  "2026-05-07T09:00:00Z",
  "2026-05-07T09:00:00+02:00",
  "2026-05-07T09:00:00-05:00",
  "2026-05-07T09:00:00.5Z",
  "2026-05-07T09:00:00.123Z",
  "2026-05-07T09:00:00",
  "2026-05-07T09:00",
  "2026-05-07 09:00",
  "2026-05-07 09:00:30",
  "2026-05-07 09:00 +02:00",
  "2026-05-07 09:00+02:00",
  "2026-05-07",
  "2026-12-31T23:59:59Z",
  "2026-01-01T00:00:00Z",
  "2026-03-29 02:30",
  "2026-03-29 02:00",
  "2026-03-29 03:00",
  "2026-10-25 02:30",
  "2026-10-25 02:00",
  "2026-10-25 03:00",
  "2026-07-01 12:00",
  "2026-01-15 12:00",
  "whenever",
  "2026-02-30T00:00:00Z",
  "2026-13-01T00:00:00Z",
  "2026-05-07T25:00:00Z",
  "May 7, 2026 09:00",
  "2026/05/07 09:00",
  "2026-5-7",
  "2026-05-07T09:00:00.123456Z",
];

const atCases = ats.map((raw) => {
  const r = parseAt(raw, new Date("2026-01-01T00:00:00Z"));
  return r.ok
    ? { raw, ok: true, ms: r.firesAt.getTime(), iso: r.firesAt.toISOString() }
    : { raw, ok: false, error: r.error };
});

mkdirSync(out, { recursive: true });
writeFileSync(
  join(out, "schedule.json"),
  JSON.stringify({ tz: process.env.TZ ?? "", duration: durCases, every: everyCases, at: atCases }, null, 2) + "\n",
);
console.log(`wrote ${out}/schedule.json`);
