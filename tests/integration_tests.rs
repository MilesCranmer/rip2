use lazy_static::lazy_static;
use predicates::str::is_match;
use predicates::Predicate;
use rand::distributions::Alphanumeric;
use rand::{Rng, SeedableRng};
use rip2::args::Args;
use rip2::record;
use rip2::util::TestMode;
use rip2::{self, util};
use rstest::rstest;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{BufReader, ErrorKind, Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Barrier, Mutex, MutexGuard, PoisonError};
use std::{env, ffi, iter};
use tempfile::{tempdir, TempDir};
use walkdir::WalkDir;

#[cfg(unix)]
use std::os::unix::fs::symlink;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

lazy_static! {
    static ref GLOBAL_LOCK: Mutex<()> = Mutex::new(());
}

fn aquire_lock() -> MutexGuard<'static, ()> {
    GLOBAL_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

struct TestEnv {
    _tmpdir: TempDir,
    graveyard: PathBuf,
    src: PathBuf,
}

impl TestEnv {
    fn new() -> Self {
        let _tmpdir = tempdir().unwrap();
        let tmpdir_pathbuf = PathBuf::from(_tmpdir.path());
        let graveyard = tmpdir_pathbuf.join("graveyard");
        let src = tmpdir_pathbuf.join("data");

        // The graveyard should be created, so we don't test this:
        // fs::create_dir_all(&graveyard).unwrap();
        fs::create_dir_all(&src).unwrap();

        Self {
            _tmpdir,
            graveyard,
            src,
        }
    }
}

struct TestData {
    data: String,
    path: PathBuf,
}

impl TestData {
    fn new(test_env: &TestEnv, filename: Option<&PathBuf>) -> Self {
        let data = rand::thread_rng()
            .sample_iter(&Alphanumeric)
            .take(100)
            .map(char::from)
            .collect::<String>();

        let path = if let Some(taken_filename) = filename {
            test_env.src.join(taken_filename)
        } else {
            test_env.src.join("test_file.txt")
        };
        let mut file = fs::File::create(&path).unwrap();
        file.write_all(data.as_bytes()).unwrap();

        Self { data, path }
    }
}

/// Test that a file is buried and unburied correctly
/// Also checks that the graveyard is deleted when decompose is true
#[rstest]
fn test_bury_unbury(#[values(false, true)] decompose: bool, #[values(false, true)] inspect: bool) {
    let _env_lock = aquire_lock();

    let test_env = TestEnv::new();
    let test_data = TestData::new(&test_env, None);
    // And is now in the graveyard
    let expected_graveyard_path = util::join_absolute(
        &test_env.graveyard,
        dunce::canonicalize(&test_data.path).unwrap(),
    );

    let mut log = Vec::new();
    rip2::run(
        &Args {
            targets: [test_data.path.clone()].to_vec(),
            graveyard: Some(test_env.graveyard.clone()),
            inspect,
            ..Args::default()
        },
        TestMode,
        &mut log,
    )
    .unwrap();
    if inspect {
        let log_s = String::from_utf8(log).unwrap();
        assert!(log_s.contains("100 B"));
    } else {
        assert!(log.is_empty());
    }

    // Verify that the file no longer exists
    assert!(!test_data.path.exists());

    // Verify that the graveyard exists
    assert!(test_env.graveyard.exists());
    assert!(expected_graveyard_path.exists());

    // with the right data
    let restored_data_from_grave = fs::read_to_string(&expected_graveyard_path).unwrap();
    assert_eq!(restored_data_from_grave, test_data.data);

    let mut log = Vec::new();
    rip2::run(
        &Args {
            graveyard: Some(test_env.graveyard.clone()),
            decompose,
            unbury: if decompose { None } else { Some(Vec::new()) },
            ..Args::default()
        },
        TestMode,
        &mut log,
    )
    .unwrap();
    let log_s = String::from_utf8(log).unwrap();
    if decompose {
        assert!(log_s.contains("Really unlink the entire graveyard?"));
    } else {
        assert!(log_s.contains("Returned"));
    }

    if decompose {
        // Verify that the graveyard is completely deleted
        assert!(!test_env.graveyard.exists());
        // And that the file was not restored
        assert!(!test_data.path.exists());
    } else {
        // Verify that the file exists in the original location with the correct data
        assert!(test_data.path.exists());
        let restored_data = fs::read_to_string(&test_data.path).unwrap();
        assert_eq!(restored_data, test_data.data);
    }
}

const ENV_VARS: [&str; 2] = ["RIP_GRAVEYARD", "XDG_DATA_HOME"];

// Delete env vars and return them
// so we can restore them later
fn cache_and_remove_env_vars() -> [Option<String>; 2] {
    // This should be the same size as ENV_VARS
    ENV_VARS.map(|key| {
        // Check if env var exists
        let value = env::var(key).ok();
        env::remove_var(key);
        value
    })
}

fn restore_env_vars(default_env_vars: [Option<String>; 2]) {
    // Iterate over the default env vars and restore them
    ENV_VARS
        .iter()
        .zip(default_env_vars.iter())
        .for_each(|(key, value)| {
            env::remove_var(key);
            if let Some(value) = value {
                env::set_var(key, value);
            }
        });
}

/// Test that we can set the graveyard from different env variables
#[rstest]
fn test_env(#[values("RIP_GRAVEYARD", "XDG_DATA_HOME")] env_var: &str) {
    let _env_lock = aquire_lock();

    let default_env_vars = cache_and_remove_env_vars();
    let test_env = TestEnv::new();
    let test_data = TestData::new(&test_env, None);
    let modified_graveyard = if env_var == "XDG_DATA_HOME" {
        // XDG version adds a "graveyard" folder
        util::join_absolute(&test_env.graveyard, "graveyard")
    } else {
        test_env.graveyard.clone()
    };
    let expected_graveyard_path = util::join_absolute(
        modified_graveyard,
        dunce::canonicalize(&test_data.path).unwrap(),
    );

    let graveyard = test_env.graveyard.clone();
    env::set_var(env_var, graveyard);

    let mut log = Vec::new();
    rip2::run(
        &Args {
            targets: [test_data.path.clone()].to_vec(),
            // We don't set the graveyard here!
            ..Args::default()
        },
        TestMode,
        &mut log,
    )
    .unwrap();

    assert!(!test_data.path.exists());
    assert!(test_env.graveyard.exists());

    let restored_data = fs::read_to_string(expected_graveyard_path).unwrap();
    assert_eq!(restored_data, test_data.data);

    restore_env_vars(default_env_vars);
}

#[rstest]
fn test_duplicate_file(
    #[values(false, true)] in_folder: bool,
    #[values(false, true)] inspect: bool,
) {
    let _env_lock = aquire_lock();

    let test_env = TestEnv::new();

    // Bury the first file
    let test_data1 = if in_folder {
        fs::create_dir(test_env.src.join("dir")).unwrap();
        TestData::new(&test_env, Some(&PathBuf::from("dir").join("file.txt")))
    } else {
        TestData::new(&test_env, Some(&PathBuf::from("file.txt")))
    };
    let expected_graveyard_path1 = util::join_absolute(
        &test_env.graveyard,
        dunce::canonicalize(&test_data1.path).unwrap(),
    );

    let mut log = Vec::new();
    rip2::run(
        &Args {
            targets: [if in_folder {
                test_data1.path.parent().unwrap().to_path_buf()
            } else {
                test_data1.path.clone()
            }]
            .to_vec(),
            graveyard: Some(test_env.graveyard.clone()),
            inspect,
            ..Args::default()
        },
        TestMode,
        &mut log,
    )
    .unwrap();

    let log_s = String::from_utf8(log).unwrap();
    if inspect && in_folder {
        assert!(log_s.contains("dir: directory"));
        assert!(log_s.contains("including:"));
        assert!(log_s.contains("to the graveyard? (y/N)"));
    }

    assert!(expected_graveyard_path1.exists());

    // Bury the second file
    let test_data2 = if in_folder {
        // TODO: Why do we need to create the whole dir?
        fs::create_dir_all(test_env.src.join("dir")).unwrap();
        TestData::new(&test_env, Some(&PathBuf::from("dir").join("file.txt")))
    } else {
        TestData::new(&test_env, Some(&PathBuf::from("file.txt")))
    };

    let path_within_graveyard = dunce::canonicalize(if in_folder {
        test_data2.path.parent().unwrap().to_path_buf()
    } else {
        test_data2.path.clone()
    })
    .unwrap();

    let expected_graveyard_path2 = util::join_absolute(
        &test_env.graveyard,
        PathBuf::from(if in_folder {
            format!("{}~1/file.txt", path_within_graveyard.to_str().unwrap())
        } else {
            format!("{}~1", path_within_graveyard.to_str().unwrap())
        }),
    );

    let mut log = Vec::new();

    rip2::run(
        &Args {
            targets: [if in_folder {
                test_data2.path.parent().unwrap().to_path_buf()
            } else {
                test_data2.path
            }]
            .to_vec(),
            graveyard: Some(test_env.graveyard.clone()),
            ..Args::default()
        },
        TestMode,
        &mut log,
    )
    .unwrap();

    // The second file will be in the same folder, but with '~1' appended
    assert!(expected_graveyard_path2.exists());

    // Navigate to the test_env.src directory
    let cur_dir = env::current_dir().unwrap();
    env::set_current_dir(&test_env.src).unwrap();
    let mut log = Vec::new();
    // Unbury using seance
    rip2::run(
        &Args {
            graveyard: Some(test_env.graveyard.clone()),
            unbury: Some(Vec::new()),
            seance: true,
            ..Args::default()
        },
        TestMode,
        &mut log,
    )
    .unwrap();

    // Now, both files should be restored, one with the original name and the other with '~1' appended
    assert!(test_data1.path.exists());
    if in_folder {
        assert!(test_env.src.join("dir~1/file.txt").exists());
    } else {
        assert!(
            test_env.src.join("file.txt~1").exists(),
            "Couldn't find file.txt~1 in {:?}",
            test_env.src
        );
    }
    env::set_current_dir(cur_dir).unwrap();
}

/// Test that big files trigger special behavior.
/// In this test, we simply delete it automatically.
#[rstest]
fn test_big_file(#[values(false, true)] force: bool) {
    let _env_lock = aquire_lock();
    let test_env = TestEnv::new();

    let big_file_path = test_env.src.join("big_file.txt");
    let file = fs::File::create(&big_file_path).unwrap();
    file.set_len(rip2::BIG_FILE_THRESHOLD + 1).unwrap();

    let expected_graveyard_path = util::join_absolute(
        &test_env.graveyard,
        dunce::canonicalize(&big_file_path).unwrap(),
    );

    let mut log = Vec::new();
    rip2::run(
        &Args {
            targets: [big_file_path.clone()].to_vec(),
            graveyard: Some(test_env.graveyard),
            force,
            ..Args::default()
        },
        TestMode,
        &mut log,
    )
    .unwrap();

    let log_s = String::from_utf8(log).unwrap();

    // In force mode, file should be copied to graveyard
    // In non-force mode, TestMode returns true for prompt, so file should be deleted
    if force {
        assert!(!big_file_path.exists());
        assert!(expected_graveyard_path.exists());
        assert!(
            !log_s.contains("About to copy a big file"),
            "Should not prompt in force mode"
        );
        assert!(
            !log_s.contains("Permanently delete this file instead?"),
            "Should not prompt in force mode"
        );
    } else {
        assert!(log_s.contains("About to copy a big file"));
        assert!(!big_file_path.exists());
        assert!(!expected_graveyard_path.exists());
        assert!(
            log_s.contains("Permanently delete this file instead?"),
            "Should prompt in non-force mode"
        );
    }
}

/// Test that running rip on the same file twice
/// throws an error
#[rstest]
fn test_same_file_twice() {
    let _env_lock = aquire_lock();

    let test_env = TestEnv::new();
    let test_data = TestData::new(&test_env, None);

    let mut log = Vec::new();
    let result = rip2::run(
        &Args {
            targets: [test_data.path.clone(), test_data.path.clone()].to_vec(),
            graveyard: Some(test_env.graveyard),
            ..Args::default()
        },
        TestMode,
        &mut log,
    );

    // Check the first use triggered the removal:
    assert!(!test_data.path.exists());

    // Check the type of error
    let err = result.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::NotFound);

    let err_msg = err.to_string();
    assert!(err_msg.contains("Cannot remove"));
    assert!(err_msg.contains("no such file or directory"));
}

fn cli_runner<I, S>(args: I, cwd: Option<&PathBuf>) -> assert_cmd::Command
where
    I: IntoIterator<Item = S>,
    S: AsRef<ffi::OsStr>,
{
    let mut cmd = assert_cmd::Command::cargo_bin("rip").unwrap();
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    for arg in args {
        cmd.arg(arg);
    }
    cmd.env("__RIP_ALLOW_RENAME", "false");
    cmd
}

fn quick_cmd_output(cmd: &mut assert_cmd::Command) -> String {
    String::from_utf8(cmd.output().unwrap().stdout).unwrap()
}

/// Basic test of actually running the CLI itself
#[rstest]
fn test_cli(
    #[values(
        "help",
        "help2",
        "bury_unbury",
        "bury_seance",
        "bury_unbury_seance",
        "inspect",
        "inspect_no"
    )]
    scenario: &str,
) {
    let _env_lock = aquire_lock();
    let test_env = TestEnv::new();

    // Early exit for some tests
    if scenario.starts_with("help") {
        // Get output
        let mut cmd = match scenario {
            "help" => cli_runner(["--help"], None),
            "help2" => cli_runner(iter::empty::<&str>(), None),
            _ => unreachable!(),
        };
        let output = cmd.output().unwrap();
        assert!(output.status.success());
        let output_stdout = String::from_utf8(output.stdout).unwrap();
        assert!(output_stdout.contains("rip: a safe and ergonomic alternative to rm"));
        assert!(output_stdout.contains("Usage:"));
        assert!(output_stdout.contains("Options:"));
        return;
    }

    let base_args = vec!["--graveyard", test_env.graveyard.to_str().unwrap()];

    fs::create_dir_all(test_env.src.join("dir")).unwrap();

    let paths = &[
        PathBuf::from("test1.txt"),
        PathBuf::from("test2.txt"),
        PathBuf::from("dir").join("test.txt"),
    ];
    let names = {
        let mut names = Vec::new();
        for name in paths {
            TestData::new(&test_env, Some(name));
            names.push(name.to_str().unwrap());
        }
        names
    };

    // TODO: Check the data contents
    match scenario {
        scenario if scenario.starts_with("inspect") => {
            let mut args = base_args.clone();
            args.push("--inspect");
            args.push(names[0]);
            let mut cmd = cli_runner(args, Some(&test_env.src));
            match scenario {
                "inspect" => cmd.write_stdin("y"),
                "inspect_no" => cmd.write_stdin("n"),
                _ => unreachable!(),
            };

            let output = cmd.output().unwrap();
            let output_stdout = String::from_utf8(output.stdout).unwrap();

            assert!(
                output_stdout.contains(format!("{} to the graveyard? (y/N)", names[0]).as_str())
            );

            // One should still have the file, and the other should not:
            match scenario {
                "inspect" => assert!(!test_env.src.join(names[0]).exists()),
                "inspect_no" => assert!(test_env.src.join(names[0]).exists()),
                _ => unreachable!(),
            }
        }
        scenario if scenario.starts_with("bury") => {
            let mut bury_args = base_args.clone();
            bury_args.extend(&names);
            let mut bury_cmd = cli_runner(&bury_args, Some(&test_env.src));
            let output_stdout = quick_cmd_output(&mut bury_cmd);
            assert!(output_stdout.is_empty());
            // Check only whitespace characters:
            assert!(output_stdout.chars().all(char::is_whitespace));

            let mut unbury_args = base_args.clone();

            if scenario.contains("unbury") {
                unbury_args.push("--unbury");
            }
            if scenario.contains("seance") {
                unbury_args.push("--seance");
            }
            let mut final_cmd = cli_runner(&unbury_args, Some(&test_env.src));
            let output_stdout = quick_cmd_output(&mut final_cmd);
            assert!(
                !output_stdout.is_empty(),
                "Output was empty for scenario: {scenario}"
            );
            if scenario.contains("seance") {
                assert!(!names
                    .iter()
                    .map(|name| {
                        let full_match = if scenario.contains("unbury") {
                            format!("{name} to")
                        } else {
                            (*name).to_string()
                        };
                        output_stdout.contains(&full_match)
                    })
                    .any(|has_name| !has_name));
            } else {
                // Only the last file should be unburied
                assert!(output_stdout.contains(names[2]));
                assert!(names
                    .iter()
                    .map(|name| output_stdout.contains(name))
                    .any(|has_name| !has_name));
            }
        }
        _ => unreachable!(),
    }
}

#[rstest]
fn test_issue_18() {
    let _env_lock = aquire_lock();
    let test_env = TestEnv::new();

    // Make a big file
    {
        let size = rip2::BIG_FILE_THRESHOLD + 1;
        let file = fs::File::create(test_env.src.join("uu_meta.zip")).unwrap();
        file.set_len(size).unwrap();
    }

    // rip it and hit return to bury it anyways
    {
        let expected_graveyard_path = util::join_absolute(
            &test_env.graveyard,
            dunce::canonicalize(test_env.src.join("uu_meta.zip")).unwrap(),
        );
        cli_runner(
            [
                "--graveyard",
                test_env.graveyard.to_str().unwrap(),
                "uu_meta.zip",
            ],
            Some(&test_env.src),
        )
        .write_stdin("\n")
        .assert()
        .stdout(is_match("About to copy a big file").unwrap())
        .stdout(is_match("delete this file instead?").unwrap())
        .stdout(is_match("y/N").unwrap());

        // Expect it to be buried
        assert!(!test_env.src.join("uu_meta.zip").exists());
        assert!(expected_graveyard_path.exists());
    }

    // Make another big file
    {
        let size = rip2::BIG_FILE_THRESHOLD + 1;
        let file = fs::File::create(test_env.src.join("gnu_meta.zip")).unwrap();
        file.set_len(size).unwrap();
    }

    // rip it with interactive mode on, but quit
    {
        let expected_graveyard_path = util::join_absolute(
            &test_env.graveyard,
            dunce::canonicalize(test_env.src.join("gnu_meta.zip")).unwrap(),
        );
        cli_runner(
            [
                "--graveyard",
                test_env.graveyard.to_str().unwrap(),
                "-i",
                "gnu_meta.zip",
            ],
            Some(&test_env.src),
        )
        .write_stdin("q\n")
        .assert()
        .stdout(is_match("gnu_meta.zip: file, ").unwrap());

        // Expect it to remain in-place:
        assert!(test_env.src.join("gnu_meta.zip").exists());
        // And not in the graveyard:
        assert!(!expected_graveyard_path.exists());

        // The graveyard record should *only* reference uu_meta.zip:
        let record_contents = fs::read_to_string(test_env.graveyard.join(record::RECORD)).unwrap();
        assert!(record_contents.contains("uu_meta.zip"));
        assert!(!record_contents.contains("gnu_meta.zip"));

        // And give this for the last bury
        let record =
            record::Record::<{ record::DEFAULT_FILE_LOCK }>::new(&test_env.graveyard).unwrap();
        let last_bury = record.get_last_bury().unwrap();
        assert!(last_bury.ends_with("uu_meta.zip"));
    }

    // rip it again but without -i
    {
        // Should still be there
        assert!(test_env.src.join("gnu_meta.zip").exists());

        let expected_graveyard_path = util::join_absolute(
            &test_env.graveyard,
            dunce::canonicalize(test_env.src.join("gnu_meta.zip")).unwrap(),
        );

        cli_runner(
            [
                "--graveyard",
                test_env.graveyard.to_str().unwrap(),
                "gnu_meta.zip",
            ],
            Some(&test_env.src),
        )
        .write_stdin("y\n")
        .assert()
        .stdout(is_match("About to copy a big file").unwrap())
        .stdout(is_match("delete this file instead?").unwrap())
        .stdout(is_match("y/N").unwrap());

        // Expect it to be permanently deleted
        assert!(!test_env.src.join("gnu_meta.zip").exists());
        assert!(!expected_graveyard_path.exists());

        // The record should not reference it anymore either
        let record_contents = fs::read_to_string(test_env.graveyard.join(record::RECORD)).unwrap();
        assert!(!record_contents.contains("gnu_meta.zip"));
    }

    return;
}

#[rstest]
fn test_graveyard_subcommand(#[values(false, true)] seance: bool) {
    let _env_lock = aquire_lock();

    let expected_graveyard = rip2::get_graveyard(None);
    let cwd = &env::current_dir().unwrap();
    let expected_gravepath =
        util::join_absolute(&expected_graveyard, dunce::canonicalize(cwd).unwrap());
    let expected_str = if seance {
        format!("{}", expected_gravepath.display())
    } else {
        format!("{}", expected_graveyard.display())
    };
    let mut args = vec!["graveyard"];
    if seance {
        args.push("-s");
    }
    cli_runner(args, None)
        .assert()
        .success()
        .stdout(expected_str);
}

#[test]
fn test_issue_112() {
    // This issue only shows up if we use the CLI, not if we use
    // the library calls directly.
    let _env_lock = aquire_lock();
    let test_env = TestEnv::new();

    // Setup: create and bury two files
    let test_data1 = TestData::new(&test_env, Some(&PathBuf::from("file1.txt")));
    let test_data2 = TestData::new(&test_env, Some(&PathBuf::from("file2.txt")));
    let path1 = test_data1.path;
    let path2 = test_data2.path;

    // Change to test dir and bury both files
    let cur_dir = env::current_dir().unwrap();
    env::set_current_dir(&test_env.src).unwrap();

    cli_runner(
        [
            "--graveyard",
            test_env.graveyard.to_str().unwrap(),
            "file1.txt",
        ],
        None,
    )
    .assert()
    .success();
    cli_runner(
        [
            "--graveyard",
            test_env.graveyard.to_str().unwrap(),
            "file2.txt",
        ],
        None,
    )
    .assert()
    .success();

    // Get file1's graveyard path via seance
    let seance_output = cli_runner(
        ["--graveyard", test_env.graveyard.to_str().unwrap(), "-s"],
        None,
    )
    .output()
    .unwrap();
    let seance_text = String::from_utf8(seance_output.stdout).unwrap();
    let file1_grave_path = seance_text
        .lines()
        .find(|line| line.contains("file1.txt"))
        .and_then(|line| line.split_whitespace().last())
        .expect("Could not find file1.txt in graveyard");

    // Try to restore file1 specifically
    let output = cli_runner(
        [
            "--graveyard",
            test_env.graveyard.to_str().unwrap(),
            "-u",
            file1_grave_path,
        ],
        None,
    )
    .output()
    .unwrap();
    let output_text = String::from_utf8(output.stdout).unwrap();

    // Verify correct behavior
    assert!(path1.exists(), "file1.txt should have been restored");
    assert!(!path2.exists(), "file2.txt should not have been restored");
    assert!(
        output_text.contains("file1.txt"),
        "Output should mention file1.txt"
    );
    assert!(
        !output_text.contains("file2.txt"),
        "Output should not mention file2.txt"
    );

    env::set_current_dir(cur_dir).unwrap();
}

#[rstest]
fn read_empty_record() {
    let _env_lock = aquire_lock();
    let test_env = TestEnv::new();
    let cwd = env::current_dir().unwrap();
    fs::create_dir(&test_env.graveyard).unwrap();
    let record = record::Record::<{ record::DEFAULT_FILE_LOCK }>::new(&test_env.graveyard).unwrap();
    let gravepath = &util::join_absolute(&test_env.graveyard, dunce::canonicalize(cwd).unwrap());
    let result = record.seance(gravepath);
    assert!(result.is_ok());
}

/// Hash the directory and all contents
fn _hash_dir(dir: &PathBuf) -> String {
    let mut hash = DefaultHasher::new();
    for f in WalkDir::new(dir).sort_by(|a, b| a.file_name().cmp(b.file_name())) {
        let f = f.unwrap();
        let path = f.path();

        // First, hash the file path
        path.hash(&mut hash);
        if path.is_dir() {
            continue;
        }

        // Then, hash the file contents
        let file = fs::File::open(path).unwrap();
        let mut reader = BufReader::new(file);
        let mut buffer = Vec::new();
        reader.read_to_end(&mut buffer).unwrap();
        buffer.hash(&mut hash);
    }
    hash.finish().to_string()
}

/// Test that with many nested directories,
/// we can still bury and unbury files
#[rstest]
fn many_nest(#[values(1, 2, 3)] seed: u64) {
    let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
    let test_env = TestEnv::new();

    // Random generators
    let pathname_len_range = 3..10;
    let depth_range = 1..5;
    let files_per_folder = 1..6;
    let bytes_range = 1..100;
    let num_folders = 50;

    // Inferred maximum number of files
    let max_num_files = (num_folders * (files_per_folder.end - 1) * (depth_range.end - 1)) as usize;

    // Vec of unique names to use
    let mut unique_rand_names = {
        let mut rand_names = Vec::new();
        while rand_names.len() < max_num_files {
            let dir_name_len = rng.gen_range(pathname_len_range.clone());
            let rand_name = (&mut rng)
                .sample_iter(&Alphanumeric)
                .take(dir_name_len)
                .map(char::from)
                .collect::<String>();
            if !rand_names.contains(&rand_name) {
                rand_names.push(rand_name);
            }
        }
        rand_names
    };

    let depths = (0..num_folders).map(|_| rng.gen_range(depth_range.clone()));
    let dirs = depths
        .map(|depth| {
            let mut path = test_env.src.clone();
            for _ in 0..depth {
                path = path.join(unique_rand_names.pop().unwrap());
            }
            path
        })
        .collect::<Vec<PathBuf>>();

    // Create the directories
    for dir in &dirs {
        fs::create_dir_all(dir).unwrap();
    }

    // Create the filenames
    let filenames = {
        let mut filenames = Vec::new();
        for dir in dirs {
            let num_files = rng.gen_range(files_per_folder.clone());
            for _ in 0..num_files {
                // Create an empty file
                let filename = dir.join(format!("{}.txt", unique_rand_names.pop().unwrap()));
                // Initialize the file
                filenames.push(filename);
            }
        }
        filenames
    };
    assert!(!filenames.is_empty());
    assert!(!unique_rand_names.is_empty());

    // Create the filenames with some data
    let num_bytes_per_file = filenames
        .iter()
        .map(|_| rng.gen_range(bytes_range.clone()) as u64)
        .collect::<Vec<u64>>();
    let data = {
        let mut data = Vec::new();
        for (filename, num_bytes) in filenames.iter().zip(num_bytes_per_file) {
            // Create a file with `num_bytes` stored
            let mut file = fs::File::create(filename).unwrap();
            let cur_data = (&mut rng)
                .sample_iter(&Alphanumeric)
                .take(num_bytes as usize)
                .map(char::from)
                .collect::<String>();
            file.write_all(cur_data.as_bytes()).unwrap();
            data.push(cur_data);
        }
        data
    };

    // Check that the first file exists
    assert!(filenames[0].exists());

    // Check that it has the right data
    {
        let cur_data = fs::read_to_string(&filenames[0]).unwrap();
        assert_eq!(cur_data, data[0]);
    }

    // Get the true size
    let true_size = fs_extra::dir::get_size(&test_env.src).unwrap();

    // Hash everything in the directory
    let original_hash = _hash_dir(&test_env.src);

    // Bury the files interactively
    let mut log = Vec::new();
    let result = rip2::run(
        &Args {
            targets: [test_env.src.clone()].to_vec(),
            graveyard: Some(test_env.graveyard.clone()),
            inspect: true,
            ..Args::default()
        },
        TestMode,
        &mut log,
    );
    assert!(result.is_ok());
    let log_s = String::from_utf8(log).unwrap();
    let expected_log_s = format!(
        "{}: directory, {} including:",
        test_env.src.display(),
        util::humanize_bytes(true_size)
    );
    assert!(log_s.contains(&expected_log_s));

    // Unbury everything
    let mut log = Vec::new();
    let result = rip2::run(
        &Args {
            graveyard: Some(test_env.graveyard.clone()),
            unbury: Some(Vec::new()),
            ..Args::default()
        },
        TestMode,
        &mut log,
    );
    assert!(result.is_ok());

    // The hash should be unchanged
    let new_hash = _hash_dir(&test_env.src);
    assert_eq!(original_hash, new_hash);
}

#[rstest]
fn test_bury_unbury_bury_unbury() {
    let _env_lock = aquire_lock();

    let test_env = TestEnv::new();
    let test_data = TestData::new(&test_env, None);
    let normalized_test_data_path = dunce::canonicalize(&test_data.path).unwrap();

    // First bury
    let expected_graveyard_path = util::join_absolute(
        &test_env.graveyard,
        dunce::canonicalize(&test_data.path).unwrap(),
    );

    let mut log = Vec::new();
    rip2::run(
        &Args {
            targets: [test_data.path.clone()].to_vec(),
            graveyard: Some(test_env.graveyard.clone()),
            ..Args::default()
        },
        TestMode,
        &mut log,
    )
    .unwrap();

    // Verify that the file is in the graveyard
    assert!(!test_data.path.exists());
    assert!(expected_graveyard_path.exists());

    // Get the record file's contents:
    let record_path = test_env.graveyard.join(record::RECORD);
    assert!(record_path.exists());
    let record_contents = fs::read_to_string(record_path.clone()).unwrap();
    println!("Initial record contents:\n{record_contents}");

    assert!(record_contents.contains(&normalized_test_data_path.display().to_string()));

    // First unbury
    let mut log = Vec::new();
    rip2::run(
        &Args {
            graveyard: Some(test_env.graveyard.clone()),
            unbury: Some(Vec::new()),
            ..Args::default()
        },
        TestMode,
        &mut log,
    )
    .unwrap();

    // Verify that the file is restored
    assert!(test_data.path.exists());
    let restored_data = fs::read_to_string(&test_data.path).unwrap();
    assert_eq!(restored_data, test_data.data);

    // Get the new record file's contents:
    assert!(record_path.exists());
    let record_contents = fs::read_to_string(record_path).unwrap();
    println!("After first unbury, record contents:\n{record_contents}");

    // The record should still have the header:
    assert!(record_contents.contains("Time"));
    assert!(record_contents.contains("Original"));
    assert!(record_contents.contains("Destination"));

    // Second bury
    let mut log = Vec::new();
    rip2::run(
        &Args {
            targets: [test_data.path.clone()].to_vec(),
            graveyard: Some(test_env.graveyard.clone()),
            ..Args::default()
        },
        TestMode,
        &mut log,
    )
    .unwrap();

    // Verify that the file is in the graveyard again
    assert!(!test_data.path.exists());
    assert!(expected_graveyard_path.exists());

    // Print the contents of the .record file
    let record_path = test_env.graveyard.join(record::RECORD);
    assert!(record_path.exists());

    // Make sure the record file contains the path
    let record_contents = fs::read_to_string(&record_path).unwrap();
    println!("Final record contents:\n{record_contents}");

    assert!(record_contents.contains(&normalized_test_data_path.display().to_string()));

    // Second unbury
    let mut log = Vec::new();
    rip2::run(
        &Args {
            graveyard: Some(test_env.graveyard),
            unbury: Some(Vec::new()),
            ..Args::default()
        },
        TestMode,
        &mut log,
    )
    .unwrap();

    // Verify that the file is restored again
    assert!(test_data.path.exists());
    let restored_data = fs::read_to_string(&test_data.path).unwrap();
    assert_eq!(restored_data, test_data.data);
}

/// Test concurrent writes to the pre-existing record file
#[cfg(not(target_os = "windows"))]
#[rstest]
fn test_concurrent_writes(#[values(true, false)] file_lock: bool) {
    if file_lock {
        _test_concurrent_writes::<true>();
    } else {
        match std::thread::available_parallelism() {
            Ok(num_threads) if num_threads.get() > 1 => {
                _test_concurrent_writes::<false>();
            }
            _ => {
                // If we don't have multiple threads, skip this test
                println!(
                    "Warning: skipping test_concurrent_writes because we don't have multiple threads"
                );
            }
        }
    }
}
fn _test_concurrent_writes<const FILE_LOCK: bool>() {
    let _env_lock = aquire_lock();
    let test_env = TestEnv::new();
    fs::create_dir(&test_env.graveyard).unwrap();
    let record = record::Record::<FILE_LOCK>::new(&test_env.graveyard).unwrap();
    let record_path = test_env.graveyard.join(record::RECORD);

    // Create two threads that will write to the record simultaneously
    let barrier = Arc::new(Barrier::new(2));

    let barrier_from_1 = barrier.clone();
    let record_from_1 = record.clone();
    let handle1 = std::thread::spawn(move || {
        barrier_from_1.wait();
        for i in 0..1000 {
            record_from_1
                .write_log(format!("src_path_{i}"), format!("dest_path_{i}"))
                .unwrap();
        }
    });

    let barrier_from_2 = barrier;
    let record_from_2 = record;
    let handle2 = std::thread::spawn(move || {
        barrier_from_2.wait();
        for i in 1000..2000 {
            record_from_2
                .write_log(format!("src_path_{i}"), format!("dest_path_{i}"))
                .unwrap();
        }
    });

    // Wait for both threads to complete
    handle1.join().unwrap();
    handle2.join().unwrap();

    let record_contents = fs::read_to_string(record_path).unwrap();

    // The file should be perfectly formatted if `with_locking` is true,
    // but corrupted if it is not
    if FILE_LOCK {
        assert!(record_contents.contains("Time"));
        assert!(record_contents.contains("Original"));
        assert!(record_contents.contains("Destination"));
    }

    let lines: Vec<&str> = record_contents.lines().collect();

    if FILE_LOCK {
        assert_eq!(lines.len(), 2001);
    }

    // Check each of the 2000 lines for corruption
    let re = regex::Regex::new(
        r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?(Z|[+-]\d{2}:\d{2})\t.+\t.+$",
    )
    .unwrap();
    let corrupted_lines = lines
        .iter()
        .skip(1)
        .filter(|line| !re.is_match(line))
        .count();
    if FILE_LOCK {
        assert_eq!(corrupted_lines, 0);
    } else {
        assert!(corrupted_lines > 0);
    }
}

#[rstest]
fn test_no_header() {
    let _env_lock = aquire_lock();
    let test_env = TestEnv::new();
    fs::create_dir_all(&test_env.graveyard).unwrap();
    let record_file = test_env.graveyard.join(".record");
    fs::write(
        &record_file,
        b"2024-12-21T16:47:21.922660-05:00\toldpath\tnewpath\n",
    )
    .unwrap();

    // Attempt to run `seance`, which will parse `.record`. We expect it to fail with
    // a helpful error message.
    let mut log = Vec::new();
    let result = rip2::run(
        &Args {
            seance: true,
            graveyard: Some(test_env.graveyard.clone()),
            ..Args::default()
        },
        TestMode,
        &mut log,
    );

    // Check that we got the right error
    let err = result.expect_err("Expected an error due to missing header");
    assert_eq!(err.kind(), ErrorKind::InvalidData);

    // Ensure the error message alerts the user to the old format
    let err_msg = err.to_string();
    assert!(
        is_match(r"Invalid record file header at .+:\s+Expected: 'Time\tOriginal\tDestination'\s+Got:\s+'.*'")
            .unwrap()
            .eval(&err_msg),
        "Unexpected error message: {err_msg}"
    );

    // Now, add the header to the top of the file and try again
    let header = "Time\tOriginal\tDestination\n";
    let existing_content = fs::read_to_string(&record_file).unwrap();
    fs::write(&record_file, format!("{header}{existing_content}")).unwrap();

    // Try running seance again - it should work this time
    let mut log = Vec::new();
    rip2::run(
        &Args {
            seance: true,
            graveyard: Some(test_env.graveyard),
            ..Args::default()
        },
        TestMode,
        &mut log,
    )
    .unwrap();
}

#[rstest]
fn test_legacy_date_format() {
    let _env_lock = aquire_lock();
    let test_env = TestEnv::new();
    fs::create_dir_all(&test_env.graveyard).unwrap();

    // Create source and destination paths with actual files
    let src_dir = test_env.src.join("nested").join("dir");
    fs::create_dir_all(&src_dir).unwrap();
    let src_path = src_dir.join("testfile.txt");
    fs::write(&src_path, "").unwrap();

    // Create destination path in graveyard mirroring source structure
    let dest_path =
        util::join_absolute(&test_env.graveyard, dunce::canonicalize(&src_path).unwrap());
    fs::create_dir_all(dest_path.parent().unwrap()).unwrap();
    // Put the actual contents here:
    fs::write(&dest_path, "test content").unwrap();
    // And delete the src file
    fs::remove_file(&src_path).unwrap();

    // Write record file with old format timestamp but new header
    let record_file = test_env.graveyard.join(".record");
    fs::write(
        record_file,
        format!(
            "Time\tOriginal\tDestination\nSat Dec 21 16:48:22 2024\t{}\t{}\n",
            src_path.display(),
            dest_path.display()
        ),
    )
    .unwrap();

    let cur_dir = env::current_dir().unwrap();
    env::set_current_dir(&test_env.src).unwrap();
    let mut log = Vec::new();
    let result = rip2::run(
        &Args {
            seance: true,
            graveyard: Some(test_env.graveyard),
            ..Args::default()
        },
        TestMode,
        &mut log,
    );
    env::set_current_dir(cur_dir).unwrap();

    // Expect error about old format
    let err = result.expect_err("Expected error from old rip format line");
    assert_eq!(err.kind(), ErrorKind::InvalidData);

    let err_msg = err.to_string();
    assert!(
        err_msg.contains("Found timestamp 'Sat Dec 21 16:48:22 2024' from old rip format"),
        "Unexpected error message: {err_msg}"
    );
}

#[rstest]
fn test_force_basic_bury(#[values(false, true)] force: bool) {
    let _env_lock = aquire_lock();
    let test_env = TestEnv::new();

    let test_data = TestData::new(&test_env, None);
    let expected_graveyard_path = util::join_absolute(
        &test_env.graveyard,
        dunce::canonicalize(&test_data.path).unwrap(),
    );

    let mut log = Vec::new();
    rip2::run(
        &Args {
            targets: [test_data.path.clone()].to_vec(),
            graveyard: Some(test_env.graveyard),
            force,
            ..Args::default()
        },
        TestMode,
        &mut log,
    )
    .unwrap();

    // File should be buried
    assert!(!test_data.path.exists());
    assert!(expected_graveyard_path.exists());

    let log_s = String::from_utf8(log).unwrap();
    assert!(!log_s.contains("Send"), "Expected no prompts");
    // No extra prompts (same for `force == false`)
}

#[rstest]
fn test_force_decompose(#[values(false, true)] force: bool) {
    let _env_lock = aquire_lock();
    let test_env = TestEnv::new();

    // Create a file in the graveyard to verify it gets deleted
    fs::create_dir_all(&test_env.graveyard).unwrap();
    let test_file = test_env.graveyard.join("test_file.txt");
    fs::write(&test_file, "test content").unwrap();

    let mut log = Vec::new();
    rip2::run(
        &Args {
            graveyard: Some(test_env.graveyard.clone()),
            decompose: true,
            force,
            ..Args::default()
        },
        TestMode,
        &mut log,
    )
    .unwrap();

    let log_s = String::from_utf8(log).unwrap();
    if force {
        assert!(
            !log_s.contains("Really unlink the entire graveyard?"),
            "Expected no prompt in force mode"
        );
    } else {
        assert!(
            log_s.contains("Really unlink the entire graveyard?"),
            "Expected prompt in non-force mode"
        );
    }
    // In both cases, graveyard should be deleted because TestMode returns true for prompts
    assert!(
        !test_env.graveyard.exists(),
        "Expected graveyard to be deleted"
    );
}

#[rstest]
fn test_force_already_in_graveyard(#[values(false, true)] force: bool) {
    let _env_lock = aquire_lock();
    let test_env = TestEnv::new();

    // Create and bury a test file first
    let test_data = TestData::new(&test_env, None);
    let expected_graveyard_path = util::join_absolute(
        &test_env.graveyard,
        dunce::canonicalize(&test_data.path).unwrap(),
    );

    // First bury normally (no force)
    let mut log = Vec::new();
    rip2::run(
        &Args {
            targets: [test_data.path.clone()].to_vec(),
            graveyard: Some(test_env.graveyard.clone()),
            ..Args::default()
        },
        TestMode,
        &mut log,
    )
    .unwrap();

    // Verify file was buried properly
    assert!(!test_data.path.exists());
    assert!(expected_graveyard_path.exists());

    // Now try to delete the file from within the graveyard
    let mut log = Vec::new();
    rip2::run(
        &Args {
            targets: [expected_graveyard_path.clone()].to_vec(),
            graveyard: Some(test_env.graveyard),
            force,
            ..Args::default()
        },
        TestMode,
        &mut log,
    )
    .unwrap();

    let log_s = String::from_utf8(log).unwrap();
    if force {
        // In force mode, should permanently delete without any messages
        assert!(!log_s.contains("is already in the graveyard"));
        assert!(!log_s.contains("Permanently unlink it?"));
    } else {
        // In non-force mode, should prompt
        assert!(log_s.contains("is already in the graveyard"));
        assert!(log_s.contains("Permanently unlink it?"));
    }
    assert!(
        !expected_graveyard_path.exists(),
        "File should be permanently deleted"
    );
}

#[cfg(unix)]
#[rstest]
fn test_force_special_file(#[values(false, true)] force: bool) {
    let _env_lock = aquire_lock();
    let test_env = TestEnv::new();

    use std::os::unix::net::UnixListener;
    let socket_path = test_env.src.join("test.sock");
    UnixListener::bind(&socket_path).unwrap();

    let result = rip2::run(
        &Args {
            targets: [socket_path.clone()].to_vec(),
            graveyard: Some(test_env.graveyard),
            force,
            ..Args::default()
        },
        TestMode,
        &mut Vec::new(),
    );

    if force {
        // In force mode, should error without prompting
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("Failed to bury file"));
    } else {
        // In non-force mode with TestMode (which returns true for prompts),
        // should succeed in deleting the file
        assert!(result.is_ok());
        assert!(!socket_path.exists());
    }
}

#[rstest]
fn test_force_inspect_error() {
    let _env_lock = aquire_lock();
    let test_env = TestEnv::new();

    let test_data = TestData::new(&test_env, None);

    let err = rip2::run(
        &Args {
            targets: [test_data.path].to_vec(),
            graveyard: Some(test_env.graveyard),
            force: true,
            inspect: true,
            ..Args::default()
        },
        TestMode,
        &mut Vec::new(),
    )
    .expect_err("Expected error when using force and inspect together");

    assert!(err
        .to_string()
        .contains("-f,--force and -i,--inspect cannot be used together"));
}

#[test]
#[cfg(unix)]
fn test_directory_permissions_preserved() {
    let _lock = aquire_lock();
    let test_env = TestEnv::new();

    // Create a private directory with restrictive permissions (700)
    let private_dir = test_env.src.join("private_dir");
    fs::create_dir(&private_dir).unwrap();

    // Set restrictive permissions on the directory (700 = rwx------)
    let mut perms = fs::metadata(&private_dir).unwrap().permissions();
    perms.set_mode(0o700);
    fs::set_permissions(&private_dir, perms).unwrap();

    // Create a file inside the private directory
    let secret_file = private_dir.join("secret.txt");
    fs::write(&secret_file, "secret content").unwrap();

    // Set normal file permissions (644 = rw-r--r--)
    let mut file_perms = fs::metadata(&secret_file).unwrap().permissions();
    file_perms.set_mode(0o644);
    fs::set_permissions(&secret_file, file_perms).unwrap();

    // Rip the file from within the private directory
    let result = rip2::run(
        &Args {
            targets: vec![secret_file.clone()],
            graveyard: Some(test_env.graveyard.clone()),
            ..Args::default()
        },
        TestMode,
        &mut Vec::new(),
    );

    assert!(result.is_ok(), "Failed to rip file: {:?}", result);

    // The file should be moved to the graveyard
    assert!(!secret_file.exists(), "File should be removed from source");

    // Find the corresponding directory in the graveyard
    let graveyard_private_dir = util::join_absolute(
        &test_env.graveyard,
        dunce::canonicalize(&private_dir).unwrap(),
    );

    assert!(
        graveyard_private_dir.exists(),
        "Graveyard directory should exist"
    );

    // Check the permissions of the directory in the graveyard
    let graveyard_perms = fs::metadata(&graveyard_private_dir).unwrap().permissions();
    let mode = graveyard_perms.mode() & 0o777;

    // CORRECT BEHAVIOR: Directory permissions should be preserved
    // The directory should maintain its restrictive 700 permissions
    assert_eq!(
        mode, 0o700,
        "Directory permissions should be preserved (expected 700, got {:o})",
        mode
    );

    // With correct permissions, the file is protected as it was originally
    let graveyard_file = graveyard_private_dir.join("secret.txt");
    assert!(graveyard_file.exists(), "File should exist in graveyard");
}

#[test]
#[cfg(unix)]
fn test_deeply_nested_directory_permissions() {
    let _lock = aquire_lock();
    let test_env = TestEnv::new();

    // Create deeply nested directories with alternating permissions
    let level1 = test_env.src.join("level1_700");
    let level2 = level1.join("level2_755");
    let level3 = level2.join("level3_701");
    let level4 = level3.join("level4_777");

    fs::create_dir(&level1).unwrap();
    fs::create_dir(&level2).unwrap();
    fs::create_dir(&level3).unwrap();
    fs::create_dir(&level4).unwrap();

    // Set different permissions at each level
    let mut perms1 = fs::metadata(&level1).unwrap().permissions();
    perms1.set_mode(0o700);
    fs::set_permissions(&level1, perms1).unwrap();

    let mut perms2 = fs::metadata(&level2).unwrap().permissions();
    perms2.set_mode(0o755);
    fs::set_permissions(&level2, perms2).unwrap();

    let mut perms3 = fs::metadata(&level3).unwrap().permissions();
    perms3.set_mode(0o701);
    fs::set_permissions(&level3, perms3).unwrap();

    let mut perms4 = fs::metadata(&level4).unwrap().permissions();
    perms4.set_mode(0o777);
    fs::set_permissions(&level4, perms4).unwrap();

    // Create a file at the deepest level
    let deep_file = level4.join("deep.txt");
    fs::write(&deep_file, "deep content").unwrap();

    // Rip the deeply nested file
    let result = rip2::run(
        &Args {
            targets: vec![deep_file.clone()],
            graveyard: Some(test_env.graveyard.clone()),
            ..Args::default()
        },
        TestMode,
        &mut Vec::new(),
    );

    assert!(result.is_ok(), "Failed to rip file");

    // Check permissions at each level in the graveyard
    let graveyard_level1 =
        util::join_absolute(&test_env.graveyard, dunce::canonicalize(&level1).unwrap());
    let graveyard_level2 =
        util::join_absolute(&test_env.graveyard, dunce::canonicalize(&level2).unwrap());
    let graveyard_level3 =
        util::join_absolute(&test_env.graveyard, dunce::canonicalize(&level3).unwrap());
    let graveyard_level4 =
        util::join_absolute(&test_env.graveyard, dunce::canonicalize(&level4).unwrap());

    // Actually all permissions ARE preserved correctly!
    let mode1 = fs::metadata(&graveyard_level1)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    let mode2 = fs::metadata(&graveyard_level2)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    let mode3 = fs::metadata(&graveyard_level3)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    let mode4 = fs::metadata(&graveyard_level4)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;

    // All directory permissions are preserved
    assert_eq!(mode1, 0o700, "level1 permissions preserved");
    assert_eq!(mode2, 0o755, "level2 permissions preserved");
    assert_eq!(mode3, 0o701, "level3 permissions preserved");
    assert_eq!(mode4, 0o777, "level4 permissions preserved");
}

#[test]
#[cfg(unix)]
fn test_directory_rip_vs_file_rip_permissions() {
    let _lock = aquire_lock();
    let test_env = TestEnv::new();

    // Create two identical directory structures
    let dir_structure1 = test_env.src.join("test1");
    let subdir1 = dir_structure1.join("subdir");
    fs::create_dir(&dir_structure1).unwrap();
    fs::create_dir(&subdir1).unwrap();

    let dir_structure2 = test_env.src.join("test2");
    let subdir2 = dir_structure2.join("subdir");
    fs::create_dir(&dir_structure2).unwrap();
    fs::create_dir(&subdir2).unwrap();

    // Set 700 permissions on both parent directories
    let mut perms = fs::metadata(&dir_structure1).unwrap().permissions();
    perms.set_mode(0o700);
    fs::set_permissions(&dir_structure1, perms.clone()).unwrap();
    fs::set_permissions(&dir_structure2, perms).unwrap();

    // Set 750 permissions on subdirectories
    let mut subperms = fs::metadata(&subdir1).unwrap().permissions();
    subperms.set_mode(0o750);
    fs::set_permissions(&subdir1, subperms.clone()).unwrap();
    fs::set_permissions(&subdir2, subperms).unwrap();

    // Create files in both subdirectories
    let file1 = subdir1.join("file.txt");
    let file2 = subdir2.join("file.txt");
    fs::write(&file1, "content").unwrap();
    fs::write(&file2, "content").unwrap();

    // Canonicalize paths BEFORE ripping (since they won't exist after)
    let canonical_dir1 = dunce::canonicalize(&dir_structure1).unwrap();
    let canonical_dir2 = dunce::canonicalize(&dir_structure2).unwrap();

    // Test 1: Rip the entire directory structure
    let result1 = rip2::run(
        &Args {
            targets: vec![dir_structure1.clone()],
            graveyard: Some(test_env.graveyard.clone()),
            ..Args::default()
        },
        TestMode,
        &mut Vec::new(),
    );
    assert!(result1.is_ok(), "Failed to rip directory");

    // Test 2: Rip just the file from the second structure
    let result2 = rip2::run(
        &Args {
            targets: vec![file2.clone()],
            graveyard: Some(test_env.graveyard.clone()),
            ..Args::default()
        },
        TestMode,
        &mut Vec::new(),
    );
    assert!(result2.is_ok(), "Failed to rip file");

    // Check permissions for directory rip (should preserve correctly)
    let graveyard_dir1 = util::join_absolute(&test_env.graveyard, canonical_dir1);
    let graveyard_subdir1 = graveyard_dir1.join("subdir");

    let dir1_mode = fs::metadata(&graveyard_dir1).unwrap().permissions().mode() & 0o777;
    let subdir1_mode = fs::metadata(&graveyard_subdir1)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;

    // When ripping entire directory, permissions ARE preserved
    assert_eq!(
        dir1_mode, 0o700,
        "Directory rip preserves parent permissions"
    );
    assert_eq!(
        subdir1_mode, 0o750,
        "Directory rip preserves subdir permissions"
    );

    // Check permissions for file rip (should preserve parent correctly)
    let graveyard_dir2 = util::join_absolute(&test_env.graveyard, canonical_dir2);
    let graveyard_subdir2 = graveyard_dir2.join("subdir");

    let dir2_mode = fs::metadata(&graveyard_dir2).unwrap().permissions().mode() & 0o777;
    let subdir2_mode = fs::metadata(&graveyard_subdir2)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;

    // File rip ALSO preserves parent directory permissions correctly
    assert_eq!(
        dir2_mode, 0o700,
        "File rip preserves parent permissions correctly"
    );

    assert_eq!(
        subdir2_mode, 0o750,
        "File rip preserves subdirectory permissions correctly"
    );
}

#[test]
#[cfg(unix)]
fn test_graveyard_maintains_700_permissions() {
    // This test ensures that the graveyard directory maintains its 700 permissions
    // even when files are moved from directories with different permissions (like 755).
    // This is critical for security - the graveyard should only be accessible by the owner.

    let _env_lock = aquire_lock();
    let test_env = TestEnv::new();

    // Create a source file in a directory with 755 permissions (standard permissions)
    let source_dir = test_env.src.join("public_dir");
    fs::create_dir_all(&source_dir).unwrap();

    // Explicitly set the source directory to 755 to ensure we're testing the right scenario
    let mut perms = fs::metadata(&source_dir).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&source_dir, perms).unwrap();

    let test_file = source_dir.join("test.txt");
    fs::write(&test_file, "test content").unwrap();

    // Canonicalize the path BEFORE ripping (since it won't exist after)
    let canonical_test_file = dunce::canonicalize(&test_file).unwrap();

    // Run rip to move the file to the graveyard
    let result = rip2::run(
        &Args {
            targets: vec![test_file.clone()],
            graveyard: Some(test_env.graveyard.clone()),
            ..Args::default()
        },
        TestMode,
        &mut Vec::new(),
    );

    assert!(result.is_ok(), "Failed to rip file");

    // Check that the graveyard exists and has 700 permissions
    assert!(test_env.graveyard.exists(), "Graveyard should exist");

    let graveyard_perms = fs::metadata(&test_env.graveyard)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;

    assert_eq!(
        graveyard_perms, 0o700,
        "Graveyard should have 700 permissions (drwx------), but has {:o}",
        graveyard_perms
    );

    // Also verify that files were successfully moved into the graveyard
    let dest_path = util::join_absolute(&test_env.graveyard, canonical_test_file);
    assert!(dest_path.exists(), "File should be moved to graveyard");
}

#[rstest]
#[cfg(unix)]
fn test_unbury_directory_permissions(
    #[values(
        false,  // restore_permissions: delete dir, check perms restored  
        true,   // preserve_existing: keep dir, change perms
    )]
    keep_dir: bool,
) {
    let _env_lock = aquire_lock();
    let test_env = TestEnv::new();

    // Setup directory with permissions
    let dir = test_env.src.join("test_dir");
    let subdir = dir.join("sub");
    fs::create_dir(&dir).unwrap();
    fs::create_dir(&subdir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&subdir, fs::Permissions::from_mode(0o700)).unwrap();

    let file = subdir.join("file.txt");
    fs::write(&file, "test").unwrap();

    // Bury file
    rip2::run(
        &Args {
            targets: vec![file.clone()],
            graveyard: Some(test_env.graveyard.clone()),
            ..Args::default()
        },
        TestMode,
        &mut Vec::new(),
    )
    .unwrap();

    if keep_dir {
        // Change permissions while dir exists
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&subdir, fs::Permissions::from_mode(0o755)).unwrap();
    } else {
        fs::remove_dir_all(&dir).unwrap();
    }

    // Unbury
    rip2::run(
        &Args {
            unbury: Some(vec![]),
            graveyard: Some(test_env.graveyard.clone()),
            ..Args::default()
        },
        TestMode,
        &mut Vec::new(),
    )
    .unwrap();

    assert!(file.exists(), "File should be restored");

    let dir_mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
    let sub_mode = fs::metadata(&subdir).unwrap().permissions().mode() & 0o777;

    if keep_dir {
        assert_eq!(dir_mode, 0o755, "Should keep current permissions");
        assert_eq!(sub_mode, 0o755, "Should keep current permissions");
    } else {
        assert_eq!(
            dir_mode, 0o755,
            "Should restore permissions (got {:o})",
            dir_mode
        );
        assert_eq!(
            sub_mode, 0o700,
            "Should restore permissions (got {:o})",
            sub_mode
        );
    }
}

#[cfg(unix)]
#[test]
fn test_issue_129_readonly_parent_dir_breaks_first_bury() {
    struct ScopedEnv {
        saved_env_vars: [Option<String>; 2],
        saved_allow_rename: Option<std::ffi::OsString>,
    }

    impl Drop for ScopedEnv {
        fn drop(&mut self) {
            std::env::remove_var("__RIP_ALLOW_RENAME");
            if let Some(v) = self.saved_allow_rename.clone() {
                std::env::set_var("__RIP_ALLOW_RENAME", v);
            }
            restore_env_vars(self.saved_env_vars.clone());
        }
    }

    let _env_lock = aquire_lock();
    let scoped = ScopedEnv {
        saved_env_vars: cache_and_remove_env_vars(),
        saved_allow_rename: std::env::var_os("__RIP_ALLOW_RENAME"),
    };

    // Force the copy path (so directory creation happens before copying).
    std::env::set_var("__RIP_ALLOW_RENAME", "false");

    let tmp = tempdir().unwrap();
    std::env::set_var("XDG_DATA_HOME", tmp.path().join("xdg-data-home"));
    let graveyard = rip2::get_graveyard(None);

    let src_root = tmp.path().join("src");
    let ro_parent = src_root.join("readonly_parent");
    let child_dir = ro_parent.join("child");
    fs::create_dir_all(&child_dir).unwrap();

    let file_path = child_dir.join("somefile.txt");
    fs::write(&file_path, b"hello\n").unwrap();

    // Read-only intermediate dir; rip2 propagates this into the graveyard,
    // but should still be able to create deeper mirrored directories.
    fs::set_permissions(&ro_parent, fs::Permissions::from_mode(0o555)).unwrap();

    let mut log = Vec::new();
    let res = rip2::run(
        &Args {
            targets: vec![file_path],
            ..Args::default()
        },
        TestMode,
        &mut log,
    );

    drop(scoped);
    res.expect("bury should succeed even if an intermediate source dir is 0555");

    let ro_parent_abs = dunce::canonicalize(&ro_parent).unwrap();
    let grave_ro_parent = util::join_absolute(&graveyard, ro_parent_abs);
    assert!(grave_ro_parent.exists(), "mirrored dir should exist");

    let grave_child_dir = grave_ro_parent.join("child");
    assert!(
        grave_child_dir.exists(),
        "child dir should be creatable under mirrored 0555 dir"
    );

    let grave_file = grave_child_dir.join("somefile.txt");
    assert!(grave_file.exists(), "file should be copied into graveyard");

    let mode = fs::metadata(&grave_ro_parent).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o555, "mirrored dir should retain 0555 perms");
}

#[rstest]
fn test_malformed_record_line() {
    let _env_lock = aquire_lock();
    let test_env = TestEnv::new();
    fs::create_dir_all(&test_env.graveyard).unwrap();
    fs::write(
        test_env.graveyard.join(".record"),
        "Time\tOriginal\tDestination\nbadline-no-tabs\n",
    )
    .unwrap();

    // A malformed line in `.record` must produce a clean error, not a panic.
    let mut log = Vec::new();
    let result = rip2::run(
        &Args {
            seance: true,
            graveyard: Some(test_env.graveyard),
            ..Args::default()
        },
        TestMode,
        &mut log,
    );
    let err = result.expect_err("malformed record line should produce an error");
    assert_eq!(err.kind(), ErrorKind::InvalidData);
    assert!(
        err.to_string().contains("Bad record format"),
        "Unexpected error message: {err}"
    );
}

#[rstest]
fn test_graveyard_is_a_file() {
    let _env_lock = aquire_lock();
    let test_env = TestEnv::new();
    let graveyard_file = test_env.src.join("regular-file");
    fs::write(&graveyard_file, "x").unwrap();

    // Pointing --graveyard at a regular file must produce a clean error,
    // not a panic while creating `.record`.
    let mut log = Vec::new();
    let result = rip2::run(
        &Args {
            targets: vec![test_env.src.join("victim")],
            graveyard: Some(graveyard_file),
            ..Args::default()
        },
        TestMode,
        &mut log,
    );
    let err = result.expect_err("graveyard as a file should produce an error");
    assert_eq!(err.kind(), ErrorKind::NotADirectory);
}

/// Burying `alias/link`, where `alias` is a symlink to a directory, must mirror
/// `alias` as a real directory in the graveyard.
#[cfg(unix)]
#[rstest]
fn test_bury_link_under_symlinked_dir() {
    let _env_lock = aquire_lock();
    let test_env = TestEnv::new();

    // `real_dir` is a real directory; `alias` is a symlink to it. The target
    // being buried (`link`) is itself a symlink, which keeps the bury code
    // from canonicalizing `alias` away.
    let real_dir = test_env.src.join("real_dir");
    fs::create_dir(&real_dir).unwrap();
    let file_target = test_env.src.join("target.txt");
    fs::write(&file_target, "data").unwrap();
    let alias = test_env.src.join("alias");
    symlink(&real_dir, &alias).unwrap();
    let link = real_dir.join("link");
    symlink(&file_target, &link).unwrap();

    let target = alias.join("link");
    let expected_grave = util::join_absolute(&test_env.graveyard, &target);
    let mut log = Vec::new();
    rip2::run(
        &Args {
            targets: [target].to_vec(),
            graveyard: Some(test_env.graveyard.clone()),
            ..Args::default()
        },
        TestMode,
        &mut log,
    )
    .expect("burying a file under a symlinked dir should succeed");

    assert!(fs::symlink_metadata(&link).is_err());
    assert!(fs::symlink_metadata(&alias)
        .unwrap()
        .file_type()
        .is_symlink());

    let grave_alias_meta = fs::symlink_metadata(expected_grave.parent().unwrap()).unwrap();
    assert!(grave_alias_meta.is_dir());
    assert!(
        !grave_alias_meta.file_type().is_symlink(),
        "mirrored `alias` dir must be a real directory"
    );
    assert!(fs::symlink_metadata(&expected_grave)
        .unwrap()
        .file_type()
        .is_symlink());
}

/// `rip -u` on a corrupt record must fail instead of restoring nothing and exiting 0.
#[rstest]
fn test_unbury_malformed_record_errors() {
    let _env_lock = aquire_lock();
    let test_env = TestEnv::new();
    let test_data = TestData::new(&test_env, None);

    // Bury a file so the graveyard holds one valid grave
    let mut log = Vec::new();
    rip2::run(
        &Args {
            targets: [test_data.path.clone()].to_vec(),
            graveyard: Some(test_env.graveyard.clone()),
            ..Args::default()
        },
        TestMode,
        &mut log,
    )
    .unwrap();
    // The source file has been moved away by the bury, so compute the grave
    // path from the still-existing source directory.
    let grave = util::join_absolute(
        &test_env.graveyard,
        dunce::canonicalize(&test_env.src)
            .unwrap()
            .join("test_file.txt"),
    );

    // Corrupt the record with a malformed line
    let record_path = test_env.graveyard.join(record::RECORD);
    let mut record_contents = fs::read_to_string(&record_path).unwrap();
    record_contents.push_str("badline-no-tabs\n");
    fs::write(&record_path, record_contents).unwrap();

    // `rip -u` (restore the last bury) must error out
    let mut log = Vec::new();
    let result = rip2::run(
        &Args {
            unbury: Some(Vec::new()),
            graveyard: Some(test_env.graveyard.clone()),
            ..Args::default()
        },
        TestMode,
        &mut log,
    );
    let err = result.expect_err("rip -u on a corrupt record should fail");
    assert_eq!(err.kind(), ErrorKind::InvalidData);

    // `rip -u <grave>` (explicit selection) must error out too
    let mut log = Vec::new();
    let result = rip2::run(
        &Args {
            unbury: Some(vec![grave]),
            graveyard: Some(test_env.graveyard.clone()),
            ..Args::default()
        },
        TestMode,
        &mut log,
    );
    let err = result.expect_err("rip -u <grave> on a corrupt record should fail");
    assert_eq!(err.kind(), ErrorKind::InvalidData);

    // The same failure is visible at the CLI level as a nonzero exit
    let output = cli_runner(
        [
            "--graveyard",
            test_env.graveyard.to_str().unwrap(),
            "--unbury",
        ],
        Some(&test_env.src),
    )
    .output()
    .unwrap();
    assert!(
        !output.status.success(),
        "rip -u on a corrupt record should exit nonzero"
    );
}

struct CurrentDirGuard(PathBuf);

impl CurrentDirGuard {
    fn set(path: &std::path::Path) -> Self {
        let prev = env::current_dir().unwrap();
        env::set_current_dir(path).unwrap();
        Self(prev)
    }
}

impl Drop for CurrentDirGuard {
    fn drop(&mut self) {
        let _ = env::set_current_dir(&self.0);
    }
}

#[test]
fn test_issue_69_unbury_by_relative_name() {
    let _env_lock = aquire_lock();
    let test_env = TestEnv::new();

    let file1 = TestData::new(&test_env, Some(&PathBuf::from("myFile1")));
    let file2 = TestData::new(&test_env, Some(&PathBuf::from("myFile2")));

    let _cwd = CurrentDirGuard::set(&test_env.src);

    // Bury both files
    let mut log = Vec::new();
    rip2::run(
        &Args {
            targets: vec![PathBuf::from("myFile1"), PathBuf::from("myFile2")],
            graveyard: Some(test_env.graveyard.clone()),
            ..Args::default()
        },
        TestMode,
        &mut log,
    )
    .unwrap();
    assert!(!file1.path.exists());
    assert!(!file2.path.exists());

    // Unbury myFile1 by relative name
    let mut log = Vec::new();
    rip2::run(
        &Args {
            unbury: Some(vec![PathBuf::from("myFile1")]),
            graveyard: Some(test_env.graveyard.clone()),
            ..Args::default()
        },
        TestMode,
        &mut log,
    )
    .unwrap();
    let log_s = String::from_utf8(log).unwrap();

    assert!(file1.path.exists(), "myFile1 should have been restored");
    assert!(!file2.path.exists(), "myFile2 should stay in graveyard");
    assert!(log_s.contains("myFile1"));
    assert!(!log_s.contains("myFile2"));
    assert_eq!(fs::read_to_string(&file1.path).unwrap(), file1.data);

    // Unbury with no args should still restore the last remaining file (myFile2)
    let mut log = Vec::new();
    rip2::run(
        &Args {
            unbury: Some(Vec::new()),
            graveyard: Some(test_env.graveyard.clone()),
            ..Args::default()
        },
        TestMode,
        &mut log,
    )
    .unwrap();
    assert!(
        file2.path.exists(),
        "rip -u with no args should restore myFile2"
    );
    assert_eq!(fs::read_to_string(&file2.path).unwrap(), file2.data);
}

#[test]
fn test_issue_69_unbury_nonexistent_errors() {
    let _env_lock = aquire_lock();
    let test_env = TestEnv::new();

    let file1 = TestData::new(&test_env, Some(&PathBuf::from("myFile1")));

    let _cwd = CurrentDirGuard::set(&test_env.src);

    rip2::run(
        &Args {
            targets: vec![PathBuf::from("myFile1")],
            graveyard: Some(test_env.graveyard.clone()),
            ..Args::default()
        },
        TestMode,
        &mut Vec::new(),
    )
    .unwrap();

    // Nonexistent relative filename
    let err = rip2::run(
        &Args {
            unbury: Some(vec![PathBuf::from("does_not_exist")]),
            graveyard: Some(test_env.graveyard.clone()),
            ..Args::default()
        },
        TestMode,
        &mut Vec::new(),
    )
    .expect_err("Expected NotFound error for nonexistent unbury target");
    assert_eq!(err.kind(), ErrorKind::NotFound);
    let msg = err.to_string();
    assert!(msg.contains("does_not_exist"), "Unexpected error: {msg}");
    assert!(
        msg.contains("myFile1"),
        "Error should suggest available files from seance: {msg}"
    );
    assert!(!file1.path.exists(), "myFile1 must not have been restored");

    // Nonexistent explicit graveyard path
    let missing_grave = util::join_absolute(
        &test_env.graveyard,
        dunce::canonicalize(&test_env.src)
            .unwrap()
            .join("missing_in_grave"),
    );
    let err = rip2::run(
        &Args {
            unbury: Some(vec![missing_grave]),
            graveyard: Some(test_env.graveyard.clone()),
            ..Args::default()
        },
        TestMode,
        &mut Vec::new(),
    )
    .expect_err("Expected NotFound error for nonexistent graveyard path");
    assert_eq!(err.kind(), ErrorKind::NotFound);
    assert!(!file1.path.exists(), "myFile1 must not have been restored");
}

#[test]
fn test_issue_69_unbury_ambiguous_versions() {
    let _env_lock = aquire_lock();
    let test_env = TestEnv::new();

    let _cwd = CurrentDirGuard::set(&test_env.src);

    // Create and bury `tmp` twice
    fs::write(test_env.src.join("tmp"), "first").unwrap();
    rip2::run(
        &Args {
            targets: vec![PathBuf::from("tmp")],
            graveyard: Some(test_env.graveyard.clone()),
            ..Args::default()
        },
        TestMode,
        &mut Vec::new(),
    )
    .unwrap();

    fs::write(test_env.src.join("tmp"), "second").unwrap();
    rip2::run(
        &Args {
            targets: vec![PathBuf::from("tmp")],
            graveyard: Some(test_env.graveyard.clone()),
            ..Args::default()
        },
        TestMode,
        &mut Vec::new(),
    )
    .unwrap();

    // Ambiguous `rip -u tmp` must error and restore neither
    let err = rip2::run(
        &Args {
            unbury: Some(vec![PathBuf::from("tmp")]),
            graveyard: Some(test_env.graveyard.clone()),
            ..Args::default()
        },
        TestMode,
        &mut Vec::new(),
    )
    .expect_err("Expected error for ambiguous unbury target");
    assert_eq!(err.kind(), ErrorKind::InvalidInput);
    let msg = err.to_string();
    assert!(msg.contains("tmp~1"), "Should list tmp~1: {msg}");
    assert!(
        msg.to_lowercase().contains("explicit"),
        "Should advise explicit graveyard path: {msg}"
    );
    assert!(!test_env.src.join("tmp").exists());
    assert!(!test_env.src.join("tmp~1").exists());

    // Explicit graveyard path works as before
    let explicit_grave = util::join_absolute(
        &test_env.graveyard,
        dunce::canonicalize(&test_env.src).unwrap().join("tmp~1"),
    );
    rip2::run(
        &Args {
            unbury: Some(vec![explicit_grave]),
            graveyard: Some(test_env.graveyard.clone()),
            ..Args::default()
        },
        TestMode,
        &mut Vec::new(),
    )
    .unwrap();
    assert!(test_env.src.join("tmp").exists());
    assert_eq!(
        fs::read_to_string(test_env.src.join("tmp")).unwrap(),
        "second"
    );
}

#[test]
fn test_issue_69_unbury_multiple_targets_atomic() {
    let _env_lock = aquire_lock();
    let test_env = TestEnv::new();

    let file1 = TestData::new(&test_env, Some(&PathBuf::from("myFile1")));
    let _cwd = CurrentDirGuard::set(&test_env.src);

    rip2::run(
        &Args {
            targets: vec![PathBuf::from("myFile1")],
            graveyard: Some(test_env.graveyard.clone()),
            ..Args::default()
        },
        TestMode,
        &mut Vec::new(),
    )
    .unwrap();

    let err = rip2::run(
        &Args {
            unbury: Some(vec![PathBuf::from("myFile1"), PathBuf::from("missing")]),
            graveyard: Some(test_env.graveyard.clone()),
            ..Args::default()
        },
        TestMode,
        &mut Vec::new(),
    )
    .expect_err("Expected error when one target is missing");
    assert_eq!(err.kind(), ErrorKind::NotFound);
    assert!(
        !file1.path.exists(),
        "Should not partially restore myFile1 when another target is missing"
    );
}

#[test]
fn test_issue_69_unbury_relative_subdir_and_dot_prefix() {
    let _env_lock = aquire_lock();
    let test_env = TestEnv::new();

    fs::create_dir_all(test_env.src.join("sub")).unwrap();
    let nested = TestData::new(&test_env, Some(&PathBuf::from("sub").join("nested.txt")));

    let _cwd = CurrentDirGuard::set(&test_env.src);

    rip2::run(
        &Args {
            targets: vec![PathBuf::from("sub/nested.txt")],
            graveyard: Some(test_env.graveyard.clone()),
            ..Args::default()
        },
        TestMode,
        &mut Vec::new(),
    )
    .unwrap();
    assert!(!nested.path.exists());

    rip2::run(
        &Args {
            unbury: Some(vec![PathBuf::from("./sub/nested.txt")]),
            graveyard: Some(test_env.graveyard.clone()),
            ..Args::default()
        },
        TestMode,
        &mut Vec::new(),
    )
    .unwrap();
    assert!(nested.path.exists());
    assert_eq!(fs::read_to_string(&nested.path).unwrap(), nested.data);
}
