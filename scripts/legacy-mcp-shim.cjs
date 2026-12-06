#!/usr/bin/env node
// Compatibility stdio proxy for legacy Glyph v2 (Electron) MCP configs
// pointing at `<install>/resources/mcp.js`. Forwards stdio straight to the `glyph-mcp` binary.
const { spawn } = require("child_process");
const path = require("path");
const fs = require("fs");

const binName = process.platform === "win32" ? "glyph-mcp.exe" : "glyph-mcp";
// Next to the install first, then the directories on PATH. Always an absolute path:
// a bare name would let Windows pick up a `glyph-mcp.exe` from the MCP client's
// current directory, which may be a project folder someone else controls.
const pathDirs = (process.env.PATH || "")
  .split(path.delimiter)
  .filter((dir) => dir && path.isAbsolute(dir));
const candidates = [
  path.resolve(__dirname, "..", binName),
  path.resolve(__dirname, "..", "MacOS", binName),
  path.resolve(__dirname, binName),
  ...pathDirs.map((dir) => path.join(dir, binName)),
];

const target = candidates.find((p) => fs.existsSync(p));
if (!target) {
  process.stderr.write(
    `Glyph MCP: ${binName} was not found next to this script or on PATH. ` +
      "Reinstall Glyph, or point your MCP client at the glyph-mcp binary directly.\n"
  );
  process.exit(1);
}
const child = spawn(target, process.argv.slice(2), {
  stdio: "inherit",
  windowsHide: true,
});

child.on("error", (err) => {
  process.stderr.write(`Failed to launch ${target}: ${err.message}\n`);
  process.exit(1);
});

child.on("exit", (code, signal) => {
  if (signal) {
    process.kill(process.pid, signal);
    return;
  }
  process.exit(code ?? 0);
});

for (const sig of ["SIGINT", "SIGTERM"]) {
  process.on(sig, () => {
    if (!child.killed) child.kill(sig);
  });
}
