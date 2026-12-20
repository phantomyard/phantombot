/**
 * A SQLite file's schema as one comparable string, shared by the schema-pin
 * tests of memory.sqlite (memory-db-schema.test.ts, invariant 102) and of the
 * search index (memory-index-schema.test.ts, invariant 103).
 */
import type { Database } from "bun:sqlite";

/**
 * The file's shape, independent of column ORDER and of DDL whitespace: an
 * ALTER appends a column to the stored CREATE statement differently from a
 * fresh CREATE, and the two must count as the same schema. It pins the
 * normalised text of every column and table-constraint definition (so
 * AUTOINCREMENT, DEFERRABLE, ON CONFLICT, CHECK, COLLATE and generated
 * expressions all count), plus what the pragmas report: columns, foreign
 * keys, WITHOUT ROWID / STRICT, indexes (columns, order, collation,
 * uniqueness, partial predicate), and any trigger or view.
 */
export function shape(db: Database): string {
  const objects = db
    .query(
      "SELECT type, name, tbl_name, sql FROM sqlite_master " +
        "WHERE name NOT LIKE 'sqlite_%' ORDER BY type, name",
    )
    .all() as Array<{ type: string; name: string; tbl_name: string; sql: string | null }>;
  const sqlOf = new Map(objects.map((o) => [o.name, o.sql ?? ""]));
  const tables = objects.filter((o) => o.type === "table");
  const out = tables.map(({ name }) => {
    const meta = db
      .query("SELECT wr, strict FROM pragma_table_list WHERE name = ?")
      .get(name) as { wr: number; strict: number } | null;
    // Every column and table-constraint definition, normalised and sorted
    // (column ORDER is not schema). This is what carries AUTOINCREMENT,
    // DEFERRABLE, ON CONFLICT clauses, CHECKs, COLLATE and generated-column
    // expressions, none of which the pragmas below expose.
    const defs = tableDefs(sqlOf.get(name) ?? "").sort();
    const cols = (
      db.query(`PRAGMA table_xinfo("${name}")`).all() as Array<{
        name: string;
        type: string;
        notnull: number;
        dflt_value: string | null;
        pk: number;
        hidden: number;
      }>
    )
      .map((c) => [c.name, c.type, c.notnull, c.dflt_value, c.pk, c.hidden])
      .sort((a, b) => String(a[0]).localeCompare(String(b[0])));
    const fks = Object.values(
      (
        db.query(`PRAGMA foreign_key_list("${name}")`).all() as Array<{
          id: number;
          seq: number;
          table: string;
          from: string;
          to: string | null;
          on_update: string;
          on_delete: string;
          match: string;
        }>
      ).reduce<Record<number, string[]>>((acc, f) => {
        (acc[f.id] ??= [`${f.table}|${f.on_update}|${f.on_delete}|${f.match}`])[
          f.seq + 1
        ] = `${f.from}->${f.to}`;
        return acc;
      }, {}),
    )
      .map((g) => g.join(";"))
      .sort();
    const indexes = (
      db.query(`PRAGMA index_list("${name}")`).all() as Array<{
        name: string;
        unique: number;
        origin: string;
        partial: number;
      }>
    )
      .map((ix) => {
        const on = (
          db.query(`PRAGMA index_xinfo("${ix.name}")`).all() as Array<{
            name: string | null;
            desc: number;
            coll: string | null;
            key: number;
          }>
        )
          .filter((c) => c.key === 1)
          .map((c) => `${c.name}${c.desc ? " DESC" : ""} ${c.coll}`);
        // Autoindex names are positional (sqlite_autoindex_<t>_N); key them
        // by what they cover instead.
        const label = ix.origin === "c" ? ix.name : ix.origin;
        const where = ix.partial
          ? norm((sqlOf.get(ix.name) ?? "").replace(/^[\s\S]*?\bWHERE\b/i, ""))
          : null;
        return [label, ix.unique, on.join(","), where];
      })
      .sort((a, b) => JSON.stringify(a).localeCompare(JSON.stringify(b)));
    return { name, wr: meta?.wr ?? 0, strict: meta?.strict ?? 0, cols, defs, fks, indexes };
  });
  const other = objects
    .filter((o) => o.type === "trigger" || o.type === "view")
    .map((o) => [o.type, o.name, norm(o.sql ?? "")]);
  return JSON.stringify(other.length ? { tables: out, other } : out);
}

/** Lower-cased, comment-free, whitespace-insensitive SQL (string literals kept). */
function norm(sql: string): string {
  let out = "";
  for (let i = 0; i < sql.length; i++) {
    const ch = sql[i];
    if (ch === "'") {
      const j = sql.indexOf("'", i + 1);
      const end = j < 0 ? sql.length : j + 1;
      out += sql.slice(i, end);
      i = end - 1;
    } else if (ch === "-" && sql[i + 1] === "-") {
      while (i < sql.length && sql[i] !== "\n") i++;
      out += " ";
    } else if (ch === "/" && sql[i + 1] === "*") {
      const j = sql.indexOf("*/", i + 2);
      i = j < 0 ? sql.length : j + 1;
      out += " ";
    } else out += (ch ?? "").toLowerCase();
  }
  return out
    .replace(/\s+/g, " ")
    .replace(/\s*([(),=<>])\s*/g, "$1")
    .trim();
}

/** The top-level column/constraint definitions of a CREATE TABLE, normalised. */
function tableDefs(sql: string): string[] {
  const s = norm(sql);
  const open = s.indexOf("(");
  if (open < 0) return [];
  const defs: string[] = [];
  let depth = 0;
  let cur = "";
  let inStr = false;
  for (let i = open + 1; i < s.length; i++) {
    const ch = s[i];
    if (ch === "'") inStr = !inStr;
    if (!inStr && ch === "(") depth++;
    if (!inStr && ch === ")") {
      if (depth === 0) break;
      depth--;
    }
    if (!inStr && depth === 0 && ch === ",") {
      defs.push(cur.trim());
      cur = "";
    } else cur += ch;
  }
  if (cur.trim()) defs.push(cur.trim());
  return defs;
}

