fn main() {
    // Only this script and the target determine the extra linker flags.
    // Editing docs or fixtures should not force a full release relink.
    println!("cargo:rerun-if-changed=build.rs");

    // The nvim_* C API symbols are resolved by Neovim when it dlopens the
    // module, so the linker must not require them at build time.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rustc-link-arg=-Wl,-undefined,dynamic_lookup");
    }
}
