"use strict";

const fs = require("node:fs");
const path = require("node:path");

function isMusl() {
  try {
    const ldd = fs.readFileSync("/usr/bin/ldd", "utf8");
    if (ldd.includes("musl")) return true;
    if (ldd.includes("GNU libc") || ldd.includes("GLIBC")) return false;
  } catch {}
  const header = process.report?.getReport?.()?.header;
  return header ? !header.glibcVersionRuntime : false;
}

function candidates(platform = process.platform, arch = process.arch) {
  if (arch !== "x64" && arch !== "arm64") return [];
  const base = `@illustar0/zzu-${platform}-${arch}`;
  switch (platform) {
    case "darwin":
      return [base];
    case "win32":
      return [`${base}-msvc`];
    case "linux": {
      const variants = isMusl() ? ["musl", "gnu"] : ["gnu", "musl"];
      return variants.map((variant) => `${base}-${variant}`);
    }
    default:
      return [];
  }
}

function tryResolveBinary(platform = process.platform, arch = process.arch) {
  const packages = candidates(platform, arch);
  const binaryName = platform === "win32" ? "zzu.exe" : "zzu";
  for (const pkg of packages) {
    try {
      const directory = path.dirname(require.resolve(`${pkg}/package.json`));
      const binaryPath = path.join(directory, "bin", binaryName);
      if (fs.existsSync(binaryPath)) {
        return { binaryPath, packages };
      }
    } catch (error) {
      if (error.code !== "MODULE_NOT_FOUND") throw error;
    }
  }
  return { binaryPath: null, packages };
}

module.exports = { tryResolveBinary };
