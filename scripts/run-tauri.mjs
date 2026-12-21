import { spawnSync } from "node:child_process";
import { createRequire } from "node:module";

import { buildWithFreshRelease, repairIncompleteSherpaCache } from "./rust-cache-guard.mjs";

const [command, ...args] = process.argv.slice(2);
if (!command) throw new Error("缺少 Tauri 子命令");

const env = { ...process.env };
if (command === "dev" && env.SAYIT_DEV_SILENT === undefined) {
  // 开发模式默认静默驻留托盘，避免 Rust 重编重启时反复把主窗口弹到前台抢焦点；
  // 需要启动即弹窗时可显式传入 SAYIT_DEV_SILENT=0。
  env.SAYIT_DEV_SILENT = "1";
}

function resolveTargetTriple(cliArgs) {
  for (let i = 0; i < cliArgs.length; i += 1) {
    const arg = cliArgs[i];
    if ((arg === "--target" || arg === "-t") && cliArgs[i + 1]) return cliArgs[i + 1];
    if (arg.startsWith("--target=")) return arg.slice("--target=".length) || null;
  }
  return null;
}

const isHelp = args.includes("--help") || args.includes("-h");
const require = createRequire(import.meta.url);
const tauriCli = require.resolve("@tauri-apps/cli/tauri.js");
const runTauri = () => {
  if (!isHelp && (command === "build" || command === "dev")) {
    const profile =
      command === "build"
        ? args.includes("--debug") || args.includes("-d")
          ? "debug"
          : "release"
        : args.includes("--release") || args.includes("-r")
          ? "release"
          : "debug";
    repairIncompleteSherpaCache({ profile, targetTriple: resolveTargetTriple(args), env });
  }
  return spawnSync(process.execPath, [tauriCli, command, ...args], {
    stdio: "inherit",
    env,
  });
};
const result = command === "build" ? buildWithFreshRelease(args, runTauri) : runTauri();
if (result.error) throw result.error;
if (result.status !== 0) process.exit(result.status ?? 1);
