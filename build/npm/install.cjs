"use strict";

const fs = require("node:fs");
const path = require("node:path");
const { tryResolveBinary } = require("./lib/resolve.cjs");

function isYarn() {
  const userAgent = process.env.npm_config_user_agent || "";
  const execPath = process.env.npm_execpath || "";
  return /\byarn\/|\byarn\.js\b/i.test(userAgent) || /\byarn\b/i.test(execPath);
}

// On POSIX (outside Yarn), atomically replace bin/zzu with the native Rust
// executable so subsequent CLI invocations run directly without spawning Node.
// On Windows, Yarn, or --ignore-scripts, bin/zzu remains the JS fallback shim.
function optimizeBinaryLink() {
  if (process.platform === "win32" || isYarn()) return;

  const { binaryPath } = tryResolveBinary();
  if (!binaryPath) return;

  const targetPath = path.join(__dirname, "bin", "zzu");
  const sourceStat = fs.statSync(binaryPath);
  try {
    const targetStat = fs.statSync(targetPath);
    if (sourceStat.dev === targetStat.dev && sourceStat.ino === targetStat.ino) {
      return;
    }
  } catch {}

  const tempPath = path.join(__dirname, "bin", `.zzu.tmp-${process.pid}`);
  try {
    try {
      fs.linkSync(binaryPath, tempPath);
    } catch {
      fs.copyFileSync(binaryPath, tempPath);
      fs.chmodSync(tempPath, 0o755);
    }
    fs.renameSync(tempPath, targetPath);
  } catch {
    // Keep the JavaScript fallback shim intact if the filesystem rejects replacement.
  } finally {
    try {
      if (fs.existsSync(tempPath)) fs.unlinkSync(tempPath);
    } catch {}
  }
}

optimizeBinaryLink();
