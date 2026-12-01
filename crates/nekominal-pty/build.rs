use std::{
    env, fs, iter,
    path::{Path, PathBuf},
};

fn main() {
    stage_conpty();
}

/// Stages the bundled pair beside Cargo's executable artifacts and in this crate's output directory,
/// which debug executables can find even when Cargo runs them from per-target build directories.
/// Run `scripts/fetch-conpty.ps1` to populate `resources/`.
fn stage_conpty() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let mut source = manifest_dir.join("resources");
    if env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("aarch64") {
        source.push("arm64");
    }
    println!("cargo:rerun-if-changed={}", source.display());

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") || !source.is_dir() {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    // Cargo puts the crate and either a separate hash directory or a combined name below `build`.
    let profile_dir = out_dir.ancestors().find(|path| path.file_name().is_some_and(|name| name == "build")).and_then(Path::parent);
    let deps_dir = profile_dir.map(|dir| dir.join("deps"));

    for name in ["conpty.dll", "OpenConsole.exe", "VERSION"] {
        let from = source.join(name);
        if !from.is_file() {
            continue;
        }
        for target in iter::once(out_dir.as_path()).chain(profile_dir).chain(deps_dir.as_deref()) {
            if target.is_dir() {
                let to = target.join(name);
                // A copy that is there already is left alone: a window that runs from this folder holds its conpty.dll open,
                // and copying over it would fail the build.
                if fs::read(&from).ok().zip(fs::read(&to).ok()).is_some_and(|(new, old)| new == old) {
                    continue;
                }
                fs::copy(&from, &to).unwrap_or_else(|e| panic!("failed to stage {name}: {e}"));
            }
        }
    }
}
