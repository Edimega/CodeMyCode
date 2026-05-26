import { existsSync, readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { spawn } from "node:child_process";

const root = resolve(new URL("..", import.meta.url).pathname);
const configPath = join(root, "src-tauri", "tauri.conf.json");
const args = new Set(process.argv.slice(2));
const shouldBundle = args.has("--bundle");
const requireSigning = process.env.CODEMYCODE_REQUIRE_SIGNING === "1";

const run = (command, commandArgs, options = {}) =>
  new Promise((resolveRun, reject) => {
    const child = spawn(command, commandArgs, {
      cwd: root,
      stdio: "inherit",
      shell: false,
      ...options,
    });
    child.on("exit", (code) => {
      if (code === 0) resolveRun();
      else reject(new Error(`${command} ${commandArgs.join(" ")} exited with ${code}`));
    });
    child.on("error", reject);
  });

const assert = (condition, message) => {
  if (!condition) throw new Error(message);
};

const config = JSON.parse(readFileSync(configPath, "utf8"));
assert(config.productName === "CodeMyCode", "tauri.conf.json productName must be CodeMyCode.");
assert(config.identifier && config.identifier.includes("."), "Tauri bundle identifier is missing.");
assert(config.bundle?.active === true, "Tauri bundle.active must be true.");
assert(Array.isArray(config.bundle?.resources), "Tauri bundle resources must be declared.");
assert(config.bundle.resources.includes("../agents"), "Agents directory must be bundled as a resource.");
for (const icon of config.bundle.icon || []) {
  assert(existsSync(join(root, "src-tauri", icon)), `Missing bundle icon: ${icon}`);
}

if (requireSigning) {
  const hasAppleSigning =
    Boolean(process.env.APPLE_SIGNING_IDENTITY) ||
    Boolean(process.env.APPLE_CERTIFICATE) ||
    Boolean(process.env.TAURI_SIGNING_PRIVATE_KEY);
  assert(
    hasAppleSigning,
    "Signing is required, but no APPLE_SIGNING_IDENTITY, APPLE_CERTIFICATE, or TAURI_SIGNING_PRIVATE_KEY is configured."
  );
}

await run("npm", ["run", "check:icons"]);
await run("npm", ["run", "build"]);
await run("cargo", ["test"], { cwd: join(root, "src-tauri") });

const tauriBuildArgs = ["run", "tauri", "--", "build", "--ci"];
if (!shouldBundle) {
  tauriBuildArgs.push("--no-bundle");
}
if (!requireSigning) {
  tauriBuildArgs.push("--no-sign");
}
await run("npm", tauriBuildArgs);

console.log(
  shouldBundle
    ? "Release validation passed with bundling enabled."
    : "Release validation passed without bundle generation. Use npm run release:signed for signing-gated bundling."
);
