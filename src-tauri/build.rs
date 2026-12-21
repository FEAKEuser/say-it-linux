fn main() {
    build_sdk_runtime_bridge();
    distribute_runtime_libs();
    // sherpa-onnx 的共享运行库由 sherpa-onnx-sys 复制到可执行文件同目录；
    // 给 Linux 二进制加上 $ORIGIN 搜索路径，免去 LD_LIBRARY_PATH。
    println!("cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN");
    println!("cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN/../lib");
    // rpm/deb 安装布局：/usr/bin/SayIt 与 /usr/lib/sayit/*.so
    println!("cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN/../lib/sayit");
    println!("cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN/../lib64/sayit");
    tauri_build::build()
}

const LINUX_SHERPA_LIBS: [&str; 2] = ["libsherpa-onnx-c-api.so", "libonnxruntime.so"];

fn build_sdk_runtime_bridge() {
    let out_dir = std::env::var("OUT_DIR").expect("Cargo 缺少 OUT_DIR");
    let output = std::path::Path::new(&out_dir).join("sayit-ai-sdk-runtime");
    let status = std::process::Command::new("node")
        .arg("../scripts/build-ai-sdk-runtime.mjs")
        .arg(&output)
        .status()
        .expect("无法启动 Node 构建 SDK Runtime bridge");
    if !status.success() {
        panic!("SDK Runtime bridge 构建失败");
    }
    println!("cargo:rerun-if-changed=../sdk-runtime");
    println!("cargo:rerun-if-changed=../scripts/build-ai-sdk-runtime.mjs");
    println!("cargo:rerun-if-changed=../package.json");
    println!("cargo:rerun-if-changed=../package-lock.json");
    println!("cargo:rerun-if-changed=../node_modules/@henjicc/ai-sdk/package.json");
}

/// sherpa-onnx-sys 构建后把共享运行库复制到当前 profile 输出目录，这里集中放到
/// `target/runtime-libs/`：打包配置引用的固定位置。tauri-build 在每个 profile 都会复制打包资源，
/// 配置若引用 `target/release`，dev、测试和 cargo check 都得先打过一次包。
fn distribute_runtime_libs() {
    let out_dir = std::env::var("OUT_DIR").expect("Cargo 缺少 OUT_DIR");
    let profile = std::env::var("PROFILE").expect("Cargo 缺少 PROFILE");
    let profile_dir = std::path::Path::new(&out_dir)
        .ancestors()
        .find(|path| path.file_name() == Some(std::ffi::OsStr::new(&profile)))
        .expect("无法从 OUT_DIR 定位 Cargo profile 输出目录");
    let manifest_dir = std::path::PathBuf::from(
        std::env::var("CARGO_MANIFEST_DIR").expect("Cargo 缺少 CARGO_MANIFEST_DIR"),
    );
    let shared_deps_profile_dir = profile_dir
        .parent()
        .and_then(|dir| dir.parent())
        .map(|root| root.join("shared-deps").join(&profile));
    let manifest_profile_dir = manifest_dir.join("target").join(&profile);
    let sources: Vec<std::path::PathBuf> = LINUX_SHERPA_LIBS
        .iter()
        .map(|name| {
            let primary = profile_dir.join(name);
            if primary.is_file() {
                return primary;
            }
            if let Some(shared_dir) = &shared_deps_profile_dir {
                let shared = shared_dir.join(name);
                if shared.is_file() {
                    return shared;
                }
            }
            let fallback = manifest_profile_dir.join(name);
            if fallback.is_file() {
                return fallback;
            }
            primary
        })
        .collect();
    let stage_dir = manifest_dir.join("target").join("runtime-libs");
    std::fs::create_dir_all(&stage_dir).expect("无法创建 target/runtime-libs");
    for entry in std::fs::read_dir(&stage_dir)
        .expect("无法读取 target/runtime-libs")
        .flatten()
    {
        if !LINUX_SHERPA_LIBS.contains(&entry.file_name().to_str().unwrap_or_default()) {
            std::fs::remove_file(entry.path())
                .unwrap_or_else(|error| panic!("无法删除 {}：{error}", entry.path().display()));
        }
    }
    for (source, name) in sources.iter().zip(LINUX_SHERPA_LIBS) {
        if !source.is_file() {
            panic!("缺少运行库 {}，无法准备打包", source.display());
        }
        copy_if_changed(source, &stage_dir.join(name));
    }
}

// 内容未变时不重写：运行中的程序或并行的打包可能正占用目标文件。
fn copy_if_changed(source: &std::path::Path, dest: &std::path::Path) {
    let same = match (std::fs::metadata(source), std::fs::metadata(dest)) {
        (Ok(source), Ok(dest)) => {
            source.len() == dest.len() && source.modified().ok() == dest.modified().ok()
        }
        _ => false,
    };
    if !same {
        std::fs::copy(source, dest).unwrap_or_else(|error| {
            panic!(
                "复制 {} 到 {} 失败：{error}",
                source.display(),
                dest.display()
            )
        });
    }
}
