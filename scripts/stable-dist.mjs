import { existsSync, lstatSync, readFileSync, readdirSync, utimesSync } from "node:fs";
import { join } from "node:path";
import { isDeepStrictEqual } from "node:util";

function snapshot(dir) {
  if (!existsSync(dir) || !lstatSync(dir).isDirectory()) return;
  const files = new Map();
  const times = new Map([[dir, lstatSync(dir).mtimeMs / 1000]]);
  for (const entry of readdirSync(dir, { recursive: true, withFileTypes: true })) {
    const file = join(entry.parentPath, entry.name);
    const stat = lstatSync(file);
    if (stat.isDirectory()) files.set(file, null);
    else if (stat.isFile() && stat.nlink === 1) files.set(file, readFileSync(file));
    else return;
    times.set(file, stat.mtimeMs / 1000);
  }
  return { files, times };
}

/** @returns {import("vite").Plugin} */
export function stableDist() {
  let dir;
  let previous;
  return {
    name: "tauri-stable-dist",
    apply: "build",
    buildStart() {
      const { root, build } = this.environment.config;
      if (build.outDir !== "dist" || !build.write) return;
      dir = join(root, build.outDir);
      previous = snapshot(dir);
    },
    writeBundle() {
      // Cargo watches the entire directory. Adding or removing an asset must
      // invalidate the build even if the remaining files have identical bytes.
      if (!previous || !isDeepStrictEqual(previous.files, snapshot(dir)?.files)) return;
      for (const [file, mtime] of previous.times) {
        utimesSync(file, lstatSync(file).atime, mtime);
      }
    },
  };
}
