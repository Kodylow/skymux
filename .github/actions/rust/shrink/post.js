// A cache restores third-party crates. This repository's own ones are newer in the next run, so they
// would only make the cache slower to load.
const fs = require("fs");
const path = require("path");

const OURS = /^(lib)?skymux/;
const PER_CRATE = [".fingerprint", "build", "deps"];

// Every folder that Cargo compiled into: target/debug, target/<triple>/release and so on.
function profiles(folder, depth = 0) {
  if (fs.existsSync(path.join(folder, ".fingerprint"))) return [folder];
  if (depth === 2 || !fs.existsSync(folder)) return [];
  return fs
    .readdirSync(folder, { withFileTypes: true })
    .filter((entry) => entry.isDirectory())
    .flatMap((entry) => profiles(path.join(folder, entry.name), depth + 1));
}

for (const profile of profiles("target")) {
  for (const entry of fs.readdirSync(profile)) {
    if (!PER_CRATE.includes(entry)) fs.rmSync(path.join(profile, entry), { recursive: true });
  }
  for (const folder of PER_CRATE.map((name) => path.join(profile, name)).filter(fs.existsSync)) {
    for (const entry of fs.readdirSync(folder)) {
      // Test programs in tests/ have names of their own, but no Rust library is a bare file.
      const isProgram = folder.endsWith("deps") && !/\.(rlib|rmeta|so|d|dylib|a)$/.test(entry);
      if (OURS.test(entry) || isProgram) fs.rmSync(path.join(folder, entry), { recursive: true });
    }
  }
}
