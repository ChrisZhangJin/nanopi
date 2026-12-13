use super::*;

#[test]
fn slash_names_skip_path_entirely() {
    // `None` PATH proves the `/`-containing branch never consults it.
    assert!(find_in("/definitely/not/here/rg", &None).is_none());
    #[cfg(unix)]
    assert!(find_in("/bin/sh", &None).is_some());
}

#[test]
#[cfg(unix)]
fn finds_only_what_is_on_the_given_path() {
    let dir = fake_path_dir(&["rg"]);
    let path = Some(dir.path().as_os_str().to_os_string());
    assert_eq!(find_in("rg", &path).unwrap(), dir.path().join("rg"));
    assert!(find_in("bash", &path).is_none());
}

#[test]
#[cfg(unix)]
fn non_executable_files_are_not_tools() {
    let dir = fake_path_dir(&[]);
    let f = dir.path().join("rg");
    std::fs::write(&f, b"not runnable\n").unwrap();
    let path = Some(dir.path().as_os_str().to_os_string());
    assert!(!is_executable(&f));
    assert!(find_in("rg", &path).is_none());
}

#[test]
fn missing_path_var_is_not_a_panic() {
    assert!(find_in("rg", &None).is_none());
}
