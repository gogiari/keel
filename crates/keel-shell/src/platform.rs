//! Platform-specific OS helpers for keel-shell.
//! Desktop builds get process RSS and filesystem watching; mobile builds compile without desktop deps.

#[cfg(not(any(target_os = "ios", target_os = "android")))]
mod imp {
    use std::path::Path;

    /// Resident set size of this process in KiB.
    pub fn rss_kb() -> Option<u64> {
        let out = std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &std::process::id().to_string()])
            .output()
            .ok()?;
        String::from_utf8_lossy(&out.stdout).trim().parse().ok()
    }

    /// Watches `dir` and invokes `on_change` whenever `manifest.json` is written or renamed.
    pub fn watch_manifest(
        dir: &Path,
        on_change: impl Fn() + Send + 'static,
    ) -> Option<Box<dyn std::any::Any>> {
        let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(ev) = res
                && ev
                    .paths
                    .iter()
                    .any(|p| p.file_name().is_some_and(|n| n == "manifest.json"))
            {
                on_change();
            }
        })
        .ok()?;
        notify::Watcher::watch(&mut watcher, dir, notify::RecursiveMode::NonRecursive).ok()?;
        Some(Box::new(watcher))
    }
}

#[cfg(any(target_os = "ios", target_os = "android"))]
mod imp {
    use std::path::Path;

    pub fn rss_kb() -> Option<u64> {
        None
    }

    pub fn watch_manifest(
        _dir: &Path,
        _on_change: impl Fn() + Send + 'static,
    ) -> Option<Box<dyn std::any::Any>> {
        None
    }
}

pub use imp::*;
