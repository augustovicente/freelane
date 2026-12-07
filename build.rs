fn main() {
    println!("cargo:rerun-if-env-changed=GITHUB_SHA");
    println!("cargo:rerun-if-env-changed=LANEMUX_GIT_SHA");
    let sha = std::env::var("GITHUB_SHA")
        .or_else(|_| std::env::var("LANEMUX_GIT_SHA"))
        .ok()
        .filter(|value| !value.trim().is_empty())
        .map(|value| value.trim().chars().take(7).collect::<String>());
    if let Some(sha) = sha {
        println!("cargo:rustc-env=LANEMUX_GIT_SHA={sha}");
    }
}
