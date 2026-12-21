// 构建本地大模型推理进程 sayit-llm（src-tauri/llm-engine），放到 Tauri 的 sidecar 目录。
// 它单独成进程：推理库与语音识别运行时各带一份 ggml，不能进同一个可执行文件。
import { spawnSync } from "node:child_process";
import { copyFileSync, existsSync, mkdirSync } from "node:fs";
import path from "node:path";

import { spawnCargo } from "./cargo-exec.mjs";
import { canReuseSidecar, writeSidecarStamp } from "./sidecar-stamp.mjs";

const linuxTriple =
  { x64: "x86_64-unknown-linux-gnu", arm64: "aarch64-unknown-linux-gnu" }[process.arch] ??
  null;
if (process.platform !== "linux") {
  console.log("llm-engine: 仅支持 Linux，当前平台已跳过。");
  process.exit(0);
}
if (!linuxTriple) {
  throw new Error(`llm-engine: Linux 仅支持 x86_64 与 aarch64，当前架构为 ${process.arch}。`);
}
const target = { built: "sayit-llm", sidecar: `sayit-llm-${linuxTriple}` };

const targetRoot = path.resolve(process.env.CARGO_TARGET_DIR ?? "src-tauri/target");
const binaries = path.resolve("src-tauri/binaries");
const outputPath = path.join(binaries, target.sidecar);
const linuxVulkan = (() => {
  const forced = process.env.SAYIT_LLM_VULKAN;
  if (forced === "0") return false;
  const vulkanSdk = process.env.VULKAN_SDK;
  const glslcCandidates = [
    process.env.VULKAN_GLSLC,
    "glslc",
    vulkanSdk && path.join(vulkanSdk, "bin", "glslc"),
  ].filter(Boolean);
  const glslcOk = glslcCandidates.some(
    (candidate) =>
      spawnSync(candidate, ["--version"], { stdio: "ignore" }).status === 0,
  );
  if (forced === "1") {
    if (!glslcOk) {
      throw new Error(
        `llm-engine: SAYIT_LLM_VULKAN=1 但找不到 glslc（已尝试：${glslcCandidates.join(", ")}）。`,
      );
    }
    return true;
  }
  const headersOk =
    existsSync("/usr/include/vulkan/vulkan.h") ||
    (vulkanSdk && existsSync(path.join(vulkanSdk, "include", "vulkan", "vulkan.h")));
  const prefixCandidates = (process.env.CMAKE_PREFIX_PATH || "")
    .split(path.delimiter)
    .filter(Boolean)
    .flatMap((prefix) => [
      path.join(prefix, "SPIRV-HeadersConfig.cmake"),
      path.join(prefix, "SPIRV-Headers", "SPIRV-HeadersConfig.cmake"),
      path.join(prefix, "share", "cmake", "SPIRV-Headers", "SPIRV-HeadersConfig.cmake"),
      path.join(prefix, "lib", "cmake", "SPIRV-Headers", "SPIRV-HeadersConfig.cmake"),
      path.join(prefix, "lib64", "cmake", "SPIRV-Headers", "SPIRV-HeadersConfig.cmake"),
    ]);
  const spirvCandidates = [
    process.env.SPIRV_HEADERS_DIR &&
      path.join(process.env.SPIRV_HEADERS_DIR, "SPIRV-HeadersConfig.cmake"),
    "/usr/share/cmake/SPIRV-Headers/SPIRV-HeadersConfig.cmake",
    "/usr/lib/cmake/SPIRV-Headers/SPIRV-HeadersConfig.cmake",
    "/usr/lib64/cmake/SPIRV-Headers/SPIRV-HeadersConfig.cmake",
    "/usr/local/share/cmake/SPIRV-Headers/SPIRV-HeadersConfig.cmake",
    vulkanSdk && path.join(vulkanSdk, "share", "cmake", "SPIRV-Headers", "SPIRV-HeadersConfig.cmake"),
    ...prefixCandidates,
  ].filter(Boolean);
  const spirvOk = spirvCandidates.some((candidate) => existsSync(candidate));
  if (!glslcOk || !headersOk || !spirvOk) return false;
  return true;
})();
const variant = linuxVulkan ? "vulkan" : "cpu";
// CPU 与 Vulkan 共用同一个输出文件，只保留一份带 variant 的指纹；切换变体必须重建。
const stampPath = path.join(
  targetRoot,
  "sidecar-stamps",
  `llm-engine-linux-${process.arch}.json`,
);
const reuse = canReuseSidecar({
  name: "llm-engine",
  outputPath,
  stampPath,
  variant,
  inputs: ["src-tauri/llm-engine", "scripts/build-llm-engine.mjs"],
});
if (reuse.skip) {
  console.log(`llm-engine: 源码未变动，复用已有二进制 ${outputPath}`);
  process.exit(0);
}

const buildArgs = ["build", "--release", "--manifest-path", "src-tauri/Cargo.toml", "-p", "sayit-llm-engine"];
if (linuxVulkan) buildArgs.push("--features", "linux-vulkan");
console.log(`llm-engine: Linux 推理后端 = ${linuxVulkan ? "Vulkan" : "CPU"}`);
const result = spawnCargo(buildArgs, { stdio: "inherit", env: { ...process.env } });
if (result.error) throw result.error;
if (result.status !== 0) process.exit(result.status ?? 1);

mkdirSync(binaries, { recursive: true });
copyFileSync(path.join(targetRoot, "release", target.built), outputPath);
writeSidecarStamp(stampPath, {
  name: "llm-engine",
  fingerprint: reuse.fingerprint,
  variant,
});
