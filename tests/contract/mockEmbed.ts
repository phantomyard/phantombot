#!/usr/bin/env bun
/**
 * A deterministic OpenAI-compatible /embeddings server for the memory
 * contract cases (memory.cases.ts). The runner spawns its steps
 * synchronously, so this has to be its own process.
 *
 *   bun tests/contract/mockEmbed.ts <port-file>
 *
 * Listens on a free port and writes it to <port-file>. `POST
 * /v1/embeddings` answers with `mockVector(input)`; `POST
 * /fail/v1/embeddings` answers HTTP 500 with an OpenAI-style error body.
 */
import { writeFileSync } from "node:fs";

import { mockVector } from "./mockVector.ts";

const portFile = process.argv[2];
if (!portFile) throw new Error("usage: mockEmbed.ts <port-file>");

const server = Bun.serve({
  hostname: "127.0.0.1",
  port: 0,
  async fetch(req) {
    const url = new URL(req.url);
    if (req.method !== "POST") return new Response("no", { status: 405 });
    if (url.pathname === "/fail/v1/embeddings") {
      return Response.json({ error: { message: "mock embedder refused" } }, { status: 500 });
    }
    if (url.pathname !== "/v1/embeddings") return new Response("no", { status: 404 });
    const body = (await req.json()) as { input?: string };
    return Response.json({ data: [{ embedding: mockVector(String(body.input ?? "")) }] });
  },
});
writeFileSync(portFile, String(server.port));
