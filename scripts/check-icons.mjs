import { createHash } from "node:crypto";
import { existsSync, readFileSync } from "node:fs";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = resolve(fileURLToPath(new URL("..", import.meta.url)));
const manifestPath = resolve(root, "src-tauri/icons/icon-manifest.json");

function sha256(path) {
  return createHash("sha256").update(readFileSync(path)).digest("hex");
}

function fail(message) {
  console.error(message);
  process.exitCode = 1;
}

if (!existsSync(manifestPath)) {
  fail("Icon manifest is missing. Run `npm run icons` to regenerate icons and the manifest.");
} else {
  const manifest = JSON.parse(readFileSync(manifestPath, "utf8"));
  const expected = {
    [manifest.source.path]: manifest.source.sha256,
    ...manifest.icons,
  };

  const mismatches = [];
  for (const [relativePath, expectedHash] of Object.entries(expected)) {
    const absolutePath = resolve(root, relativePath);
    if (!existsSync(absolutePath)) {
      mismatches.push(`${relativePath}: missing`);
      continue;
    }

    const actualHash = sha256(absolutePath);
    if (actualHash !== expectedHash) {
      mismatches.push(`${relativePath}: expected ${expectedHash}, got ${actualHash}`);
    }
  }

  if (mismatches.length > 0) {
    console.error("Icon files changed outside the controlled icon pipeline:");
    for (const mismatch of mismatches) {
      console.error(`- ${mismatch}`);
    }
    console.error("\nIf the logo change is intentional, run `npm run icons` and review the updated icon files.");
    process.exitCode = 1;
  } else {
    console.log("Icon manifest verified.");
  }
}
