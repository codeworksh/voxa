use std::{
    env, fs,
    path::PathBuf,
    process,
    sync::atomic::{AtomicUsize, Ordering},
};
use voxa_platform::instance::{SingleInstance, SingleInstanceError};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn lock_path(name: &str) -> PathBuf {
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = env::temp_dir().join(format!("voxa-instance-{}-{id}", process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

#[test]
fn second_instance_is_rejected_until_the_first_guard_drops() {
    let path = lock_path("instance.lock");
    let first = SingleInstance::acquire(&path).unwrap();
    assert_eq!(
        SingleInstance::acquire(&path).unwrap_err(),
        SingleInstanceError::AlreadyRunning
    );
    drop(first);
    // Dropping releases the OS lock; a fresh instance can acquire it.
    let _next = SingleInstance::acquire(&path).unwrap();
    let _ = fs::remove_file(path);
}

#[test]
fn independent_lock_paths_can_both_acquire() {
    let one = lock_path("one.lock");
    let two = lock_path("two.lock");
    let _first = SingleInstance::acquire(&one).unwrap();
    let _second = SingleInstance::acquire(&two).unwrap();
    let _ = fs::remove_file(one);
    let _ = fs::remove_file(two);
}

#[test]
fn relative_missing_parent_and_symlink_paths_fail_closed() {
    assert_eq!(
        SingleInstance::acquire("relative-instance.lock").unwrap_err(),
        SingleInstanceError::Unavailable
    );
    let missing = env::temp_dir()
        .join(format!("voxa-missing-parent-{}", process::id()))
        .join("instance.lock");
    assert_eq!(
        SingleInstance::acquire(&missing).unwrap_err(),
        SingleInstanceError::Unavailable
    );
    #[cfg(unix)]
    {
        let target = lock_path("target.lock");
        let link = target.with_file_name("link.lock");
        fs::write(&target, b"keep").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(
            SingleInstance::acquire(&link).unwrap_err(),
            SingleInstanceError::Unavailable
        );
        let _ = fs::remove_file(link);
        let _ = fs::remove_file(target);
    }
}
