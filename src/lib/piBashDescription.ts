/**
 * Give the embedded pi engine's `bash` tool an optional `description` field,
 * the way claude's Bash tool has one, so a pi/native turn's PhantomChat
 * activity bubble shows "Checking deploy logs" instead of "Running kubectl".
 *
 * pi lets an extension replace a built-in by registering a tool of the same
 * name. This keeps pi's own bash definition (execution, output shape,
 * renderers) and changes only the schema and prompt text: the extra field is
 * ignored by pi's execute, which reads `command` and `timeout` only. The
 * activity feed picks the field up through `buildToolCall`, which already
 * reads `input.description` from any harness's tool args.
 *
 * Off in a bounded (sandboxed) turn: there the security extension allows only
 * its own tools, and the tool surface stays exactly as it was.
 */

import { createBashToolDefinition } from "@earendil-works/pi-coding-agent";
import { ENV_SECURITY_SESSION } from "../security/session.ts";

export const BASH_DESCRIPTION_FIELD_HELP =
  "One short plain-English line (about 3-7 words) saying what this command does, " +
  "e.g. 'Checking PR status' or 'Reading deploy logs'. Shown live to the user. " +
  "Never put secrets, tokens, URLs or full paths in it.";

export const BASH_DESCRIPTION_GUIDELINE =
  "Always set bash's `description` to a short plain-English line saying what the command does; it is shown live to the user.";

/** The slice of pi's ExtensionAPI this extension uses. */
export interface BashDescriptionApi {
  registerTool(tool: Record<string, unknown>): void;
}

/** pi's bash definition with the optional `description` parameter added. */
export function bashWithDescription(cwd: string = process.cwd()): Record<string, unknown> {
  const base = createBashToolDefinition(cwd) as unknown as Record<string, unknown> & {
    parameters: { properties: Record<string, unknown>; required?: string[] };
    promptGuidelines?: string[];
  };
  // Extend pi's own schema object rather than rebuilding it with our typebox:
  // pi bundles a different typebox version, so its schema stays the source.
  // Not listed in `required`, so the field is optional.
  return {
    ...base,
    parameters: {
      ...base.parameters,
      properties: {
        ...base.parameters.properties,
        description: { type: "string", description: BASH_DESCRIPTION_FIELD_HELP },
      },
    },
    promptGuidelines: [...(base.promptGuidelines ?? []), BASH_DESCRIPTION_GUIDELINE],
  };
}

export function phantombotBashDescriptionExtension(
  pi: BashDescriptionApi,
  env: NodeJS.ProcessEnv = process.env,
): void {
  if (env[ENV_SECURITY_SESSION] !== undefined) return;
  pi.registerTool(bashWithDescription());
}
