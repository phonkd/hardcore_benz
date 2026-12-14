// Link libevdi from EVDI_LIB_DIR, with an rpath so the binary runs.
//
// libevdi's SONAME is `libevdi.so.1`, but nixpkgs installs only `libevdi.so`, so a binary linked
// against it asks the loader for a file that does not exist. The Nix package points
// EVDI_LIB_DIR at a directory that has both names (see nix/package.nix). Pointed at a plain
// evdi (the dev shell), provide the missing name from a directory of our own and put it first on
// the rpath.
fn main() {
    println!("cargo:rerun-if-env-changed=EVDI_LIB_DIR");
    let Ok(dir) = std::env::var("EVDI_LIB_DIR") else {
        return;
    };
    println!("cargo:rustc-link-search=native={dir}");
    if !std::path::Path::new(&dir).join("libevdi.so.1").exists() {
        let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("evdi");
        std::fs::create_dir_all(&out).unwrap();
        let link = out.join("libevdi.so.1");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(format!("{dir}/libevdi.so"), &link).unwrap();
        println!("cargo:rustc-link-arg=-Wl,-rpath,{}", out.display());
    }
    println!("cargo:rustc-link-arg=-Wl,-rpath,{dir}");
}
