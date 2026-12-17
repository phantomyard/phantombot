import { createResource, Show } from "solid-js";
import { appInfo } from "./core";

export function App() {
  const [info] = createResource(appInfo);

  return (
    <main class="shell">
      <h1>Phantomyard</h1>
      <Show
        when={info()}
        fallback={<p class="muted">{info.error ? "Core unavailable" : "Starting…"}</p>}
      >
        {(i) => (
          <p class="muted">
            {i().binary} v{i().version}
          </p>
        )}
      </Show>
    </main>
  );
}
