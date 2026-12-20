import { afterEach, describe, expect, test } from "bun:test";
import { windowsSystemTool } from "../src/lib/filePermissions.ts";

// Git Bash / MSYS put coreutils' `whoami` ahead of System32 on PATH; it prints
// no SID, so fresh vault creation failed on Windows (#855). The helper must
// always name the System32 binary by absolute path.
describe("windowsSystemTool", () => {
  const saved = { a: process.env.SystemRoot, b: process.env.SYSTEMROOT };
  afterEach(() => {
    process.env.SystemRoot = saved.a;
    process.env.SYSTEMROOT = saved.b;
    if (saved.a === undefined) delete process.env.SystemRoot;
    if (saved.b === undefined) delete process.env.SYSTEMROOT;
  });

  test("uses %SystemRoot%\\System32", () => {
    process.env.SystemRoot = "D:\\Win\\";
    expect(windowsSystemTool("whoami", "win32")).toBe("D:\\Win\\System32\\whoami.exe");
  });

  test("keeps the bare name off Windows", () => {
    expect(windowsSystemTool("whoami", "linux")).toBe("whoami");
  });

  test("falls back to C:\\Windows when SystemRoot is unset", () => {
    delete process.env.SystemRoot;
    delete process.env.SYSTEMROOT;
    expect(windowsSystemTool("icacls", "win32")).toBe("C:\\Windows\\System32\\icacls.exe");
  });
});
