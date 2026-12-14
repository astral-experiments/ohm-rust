use super::*;

#[test]
fn test_timestamp_serialization() {
    for i in 0..1_000u64 {
        let time = UNIX_EPOCH + Duration::new(i * 1_434_578, (i as u32) * 239_000);
        let s = timestamp_to_string(time);
        assert_eq!(Ok(time), string_to_timestamp(&s));
    }
}

#[test]
fn test_find_source_directory_in_iter() {
    // Find newest
    assert_eq!(
        find_source_directory_in_iter(
            [
                PathBuf::from("crate-dir/s-3234-0000-svh"),
                PathBuf::from("crate-dir/s-2234-0000-svh"),
                PathBuf::from("crate-dir/s-1234-0000-svh")
            ]
            .into_iter(),
        ),
        Some(PathBuf::from("crate-dir/s-3234-0000-svh"))
    );

    // Filter out "-working"
    assert_eq!(
        find_source_directory_in_iter(
            [
                PathBuf::from("crate-dir/s-3234-0000-working"),
                PathBuf::from("crate-dir/s-2234-0000-svh"),
                PathBuf::from("crate-dir/s-1234-0000-svh")
            ]
            .into_iter(),
        ),
        Some(PathBuf::from("crate-dir/s-2234-0000-svh"))
    );

    // Handle empty
    assert_eq!(find_source_directory_in_iter([].into_iter()), None);

    // Handle only working
    assert_eq!(
        find_source_directory_in_iter(
            [
                PathBuf::from("crate-dir/s-3234-0000-working"),
                PathBuf::from("crate-dir/s-2234-0000-working"),
                PathBuf::from("crate-dir/s-1234-0000-working")
            ]
            .into_iter(),
        ),
        None
    );
}

#[test]
fn test_replace_hard_link_with_copy_unshares_hard_link() {
    let dir = rustc_fs_util::TempDirBuilder::new().tempdir_in(std::env::temp_dir()).unwrap();
    let file = dir.path().join("file");
    let link = dir.path().join("link");
    std_fs::write(&file, b"original").unwrap();
    std_fs::hard_link(&file, &link).unwrap();

    replace_hard_link_with_copy(&link).unwrap();

    std_fs::write(&file, b"changed").unwrap();
    assert_eq!(std_fs::read(&link).unwrap(), b"original");
    assert!(!link.with_added_extension("tmp").exists());
}

#[test]
fn small_ohm_check_requires_a_finalized_check_graph() {
    let dir = rustc_fs_util::TempDirBuilder::new().tempdir_in(std::env::temp_dir()).unwrap();
    let root = dir.path();
    let session = |bucket: &str, name: &str| {
        let path = root.join(bucket).join(name);
        std_fs::create_dir_all(&path).unwrap();
        path
    };
    let current = session("sample-a", "s-1234-0000-svh");
    std_fs::write(current.join(BUILD_DEP_GRAPH), b"build").unwrap();
    let working = session("sample-b", "s-1234-0000-working");
    std_fs::write(working.join(CHECK_DEP_GRAPH), b"check").unwrap();
    let other = session("sample_test-a", "s-1234-0000-svh");
    std_fs::write(other.join(CHECK_DEP_GRAPH), b"check").unwrap();
    assert!(!has_small_ohm_check(root, "sample"));

    std_fs::rename(&working, working.with_file_name("s-1234-0000-svh")).unwrap();
    assert!(has_small_ohm_check(root, "sample"));

    let large = std_fs::File::create(current.join(CHECK_DEP_GRAPH)).unwrap();
    large.set_len(32 * 1024 * 1024 + 1).unwrap();
    assert!(!has_small_ohm_check(root, "sample"));
    large.set_len(1024).unwrap();
    assert!(has_small_ohm_check(root, "sample"));

    for n in 0..8 {
        session(&format!("sample-{n}"), "s-1234-0000-svh");
    }
    assert!(!has_small_ohm_check(root, "sample"));
}
