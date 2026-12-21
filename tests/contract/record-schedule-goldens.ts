// R2: records the TypeScript schedule parser (src/lib/scheduleParser.ts) for
// fixed inputs so the Rust port (app/engine/src/schedule.rs) is tested byte
// for byte. TS test tooling: deleted with TypeScript at R9; the goldens stay.
// Run: TZ=Europe/Amsterdam bun tests/contract/record-schedule-goldens.ts
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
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

// ---------------------------------------------------------------------------
// Cron (src/lib/cronSchedule.ts). Fixed `from` instants and named zones, so
// the recorder's own clock and TZ do not decide any answer.
import {
  classifyCadence,
  defaultReviewIntervalMs,
  nextFire,
  operatorTimeZone,
  validateCron,
  type Cadence,
} from "../../src/lib/cronSchedule.ts";

const TZ_AMS = "Europe/Amsterdam";
const TZ_NY = "America/New_York";

const cronExprs = [
  // valid, plain
  "* * * * *",
  "*/15 * * * *",
  "*/30 * * * *",
  "0 * * * *",
  "0 9 * * *",
  "0 2 * * *",
  "0 0 * * 0",
  "0 0 * * 6",
  "0 0 * * 7",
  "0 0 * * 1",
  "0 0 1 * *",
  "0 0 */2 * *",
  "0 */6 * * *",
  "15,45 8-10 * * 1-5",
  "0 0 29 2 *",
  "0 0 31 * *",
  "0 0 1 1 *",
  "0 0 1 * 1",
  "0 0 13 * 5",
  "0 9 * * 07",
  "0 9 * * 00",
  "5-55/10 * * * *",
  "? * * * *",
  "0 0 ? * 1",
  "30 2 * * *",
  // invalid or outside the plain subset
  "61 * * * *",
  "*/0 * * * *",
  "0 * *",
  "0 9 * * * *",
  "not a cron",
  "",
  "0 0 * * 0,7",
  "0 0 * JAN MON",
  "0 0 L * *",
  "0 0 * * 5#2",
  "0 0 32 * *",
  "5-1 * * * *",
];

const froms = [
  "2026-01-10T00:00:00Z",
  "2026-07-10T00:00:00Z",
  "2026-05-02T09:00:00Z",
  "2026-05-02T14:00:00Z",
  "2026-03-28T22:00:00Z",
  "2026-10-24T22:00:00Z",
  "2026-12-31T23:59:30Z",
  "2026-03-28T00:00:00Z",
  "2026-10-25T00:00:00Z",
].map((s) => new Date(s));

const validations = cronExprs.map((expr) => {
  const r = validateCron(expr, TZ_AMS);
  return r.ok ? { expr, ok: true } : { expr, ok: false, error: r.error };
});

const nextFires: Array<Record<string, unknown>> = [];
for (const tz of [TZ_AMS, TZ_NY]) {
  for (const expr of cronExprs) {
    for (const from of froms) {
      try {
        const d = nextFire(expr, from, tz);
        nextFires.push({ tz, expr, from: from.toISOString(), next: d.getTime(), iso: d.toISOString() });
      } catch (e) {
        nextFires.push({ tz, expr, from: from.toISOString(), error: (e as Error).message });
      }
    }
  }
}

const cadenceExprs = ["* * * * *", "*/15 * * * *", "0 * * * *", "0 */2 * * *", "0 9 * * *", "0 0 * * 1", "0 0 1 * *"];
const cadences = cadenceExprs.map((expr) => {
  const c = classifyCadence(expr, new Date("2026-05-02T09:00:00Z"), TZ_AMS);
  return { expr, cadence: c, reviewMs: defaultReviewIntervalMs(c) };
});
const cadenceList: Cadence[] = ["subhourly", "hourly", "daily", "weekly", "monthly"];
const reviewIntervals = Object.fromEntries(cadenceList.map((c) => [c, defaultReviewIntervalMs(c)]));

const cron = {
  operatorTimeZone: operatorTimeZone(),
  validations,
  nextFires,
  cadences,
  reviewIntervals,
};

const p = join(out, "schedule.json");
const prior = JSON.parse(readFileSync(p, "utf8")) as Record<string, unknown>;
writeFileSync(p, JSON.stringify({ ...prior, cron }, null, 2) + "\n");
console.log(`wrote ${p} (cron: ${nextFires.length} nextFire cases)`);
