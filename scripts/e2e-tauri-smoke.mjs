import { existsSync } from "node:fs";
import { access } from "node:fs/promises";
import { join, resolve } from "node:path";
import { spawn } from "node:child_process";

const root = resolve(new URL("..", import.meta.url).pathname);
const timeoutMs = Number(process.env.CODEMYCODE_E2E_TIMEOUT_MS || 9000);

const run = (command, args, options = {}) =>
  new Promise((resolveRun, reject) => {
    const child = spawn(command, args, {
      cwd: root,
      stdio: "inherit",
      shell: false,
      ...options,
    });
    child.on("exit", (code) => {
      if (code === 0) resolveRun();
      else reject(new Error(`${command} ${args.join(" ")} exited with ${code}`));
    });
    child.on("error", reject);
  });

const findBinary = async () => {
  const candidates = [
    join(root, "src-tauri", "target", "debug", "tauri-app"),
    join(root, "src-tauri", "target", "release", "tauri-app"),
    join(root, "src-tauri", "target", "debug", "tauri-app.exe"),
    join(root, "src-tauri", "target", "release", "tauri-app.exe"),
  ];
  for (const candidate of candidates) {
    if (!existsSync(candidate)) continue;
    await access(candidate);
    return candidate;
  }
  throw new Error("Could not find the built Tauri desktop binary.");
};

await run("npm", ["run", "tauri", "--", "build", "--debug", "--no-bundle", "--ci"]);
const binary = await findBinary();

await new Promise((resolveRun, reject) => {
  const child = spawn(binary, [], {
    cwd: root,
    stdio: ["ignore", "pipe", "pipe"],
    env: {
      ...process.env,
      CODEMYCODE_E2E: "1",
      RUST_BACKTRACE: "1",
    },
  });
  let output = "";
  const collect = (chunk) => {
    output += chunk.toString();
  };
  child.stdout.on("data", collect);
  child.stderr.on("data", collect);
  child.on("error", reject);
  child.on("exit", (code) => {
    if (code === null || code === 0) return;
    reject(new Error(`Tauri app exited early with ${code}\n${output}`));
  });

  setTimeout(() => {
    if (child.exitCode !== null) {
      reject(new Error(`Tauri app exited before smoke timeout.\n${output}`));
      return;
    }
    child.kill("SIGTERM");
    resolveRun();
  }, timeoutMs);
});

console.log(`Tauri E2E smoke passed: desktop binary stayed alive for ${timeoutMs}ms.`);
