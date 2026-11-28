fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=WT_BUILD_ID");
    println!("cargo:rerun-if-env-changed=WT_LAUNCHED_BUILD_ID");
    // An identity inherited from the wt that launched this shell names that
    // installed build, not this one: only a different value is a request.
    let launched = std::env::var("WT_LAUNCHED_BUILD_ID").ok();
    let requested = std::env::var("WT_BUILD_ID").ok();
    if requested.is_some() && requested == launched {
        println!(
            "cargo:warning=WT_BUILD_ID is the identity of the wt that launched this shell, so this build is a dev build; unset WT_LAUNCHED_BUILD_ID to stamp that identity on purpose"
        );
    }
    let build = requested
        .filter(|build| Some(build) != launched.as_ref())
        .unwrap_or_else(|| format!("dev-{}", env!("CARGO_PKG_VERSION")));
    assert!(
        !build.is_empty()
            && build
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte)),
        "WT_BUILD_ID must be a safe release identifier"
    );
    let target = std::env::var("TARGET").expect("Cargo supplies TARGET to build scripts");
    println!("cargo:rustc-env=WT_BUILD_ID={build}");
    println!("cargo:rustc-env=WT_TARGET={target}");
}
