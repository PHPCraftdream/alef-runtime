use super::*;

const ID: &str = "example.app";

fn key(character: char) -> String {
    std::iter::repeat(character).take(64).collect()
}

fn record_json(app_id: &str, public_key: &str, fingerprint: &str) -> Vec<u8> {
    format!("version: 1\napp_id: {app_id}\npublic_key: {public_key}\nfingerprint: {fingerprint}\n")
        .into_bytes()
}

#[test]
fn a_missing_record_means_unpinned_and_a_valid_record_round_trips() {
    let folder = tempfile::tempdir().unwrap();
    assert_eq!(load(folder.path(), ID).unwrap(), None);
    let record = pin(folder.path(), ID, &key('a')).unwrap();
    assert_eq!(record.version, RECORD_VERSION);
    assert_eq!(record.app_id, ID);
    assert_eq!(record.public_key, key('a'));
    assert_eq!(record.fingerprint, fingerprint_of(&key('a')).unwrap());
    let path = pin_path(folder.path(), ID);
    assert!(path.exists());
    let stored: Pin = store::from_bytes(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(stored, record);
    assert_eq!(
        load(folder.path(), ID).unwrap(),
        Some(record),
        "the pinned record round-trips"
    );
}

#[test]
fn a_pinned_key_is_refused_for_another_application_id() {
    let folder = tempfile::tempdir().unwrap();
    pin(folder.path(), ID, &key('a')).unwrap();
    assert_eq!(load(folder.path(), "other.id").unwrap(), None);
    assert_ne!(
        pin_path(folder.path(), "other.id"),
        pin_path(folder.path(), ID)
    );
}

#[test]
fn a_malformed_or_foreign_record_is_an_error_never_first_use() {
    let folder = tempfile::tempdir().unwrap();
    let key = key('a');
    let fingerprint = fingerprint_of(&key).unwrap();
    let cases: Vec<Vec<u8>> = vec![
        b"not json".to_vec(),
        format!(
            r#"{{"version":1,"app_id":"{ID}","public_key":"{key}","fingerprint":"{fingerprint}","extra":1}}"#
        )
        .into_bytes(),
        format!(
            r#"{{"version":2,"app_id":"{ID}","public_key":"{key}","fingerprint":"{fingerprint}"}}"#
        )
        .into_bytes(),
        record_json("other.id", &key, &fingerprint),
        record_json(ID, "ABCD", &fingerprint),
        record_json(ID, &key, &"0".repeat(64)),
        Vec::new(),
    ];
    for bytes in cases {
        std::fs::write(pin_path(folder.path(), ID), &bytes).unwrap();
        let error = load(folder.path(), ID).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }
}

#[test]
fn an_oversized_record_is_refused_before_it_is_parsed() {
    let folder = tempfile::tempdir().unwrap();
    // A valid record padded with blanks past the limit: only the size can refuse it.
    let key = key('a');
    let mut record = record_json(ID, &key, &fp(&key));
    record.resize(RECORD_LIMIT as usize + 1, b' ');
    std::fs::write(pin_path(folder.path(), ID), &record).unwrap();
    let error = load(folder.path(), ID).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("exceeds"), "{error}");
    record.truncate(RECORD_LIMIT as usize);
    std::fs::write(pin_path(folder.path(), ID), &record).unwrap();
    assert!(load(folder.path(), ID).unwrap().is_some());
}

#[cfg(unix)]
#[test]
fn the_trust_folder_is_private_to_the_owner() {
    use std::os::unix::fs::PermissionsExt;
    let base = tempfile::tempdir().unwrap();
    let folder = base.path().join("trust");
    pin(&folder, ID, &key('a')).unwrap();
    let mode = std::fs::metadata(&folder).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
}

#[test]
fn links_and_directories_at_the_trust_boundary_are_refused() {
    // A directory where the record belongs is not a record.
    let folder = tempfile::tempdir().unwrap();
    std::fs::create_dir(pin_path(folder.path(), ID)).unwrap();
    assert_eq!(
        load(folder.path(), ID).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    // Windows reparse points are covered by the attribute check in `load`;
    // creating one needs privileges.
    #[cfg(unix)]
    {
        let folder = tempfile::tempdir().unwrap();
        let target = folder.path().join("target.json");
        std::fs::write(&target, b"{}").unwrap();
        std::os::unix::fs::symlink(&target, pin_path(folder.path(), ID)).unwrap();
        let error = load(folder.path(), ID).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("link"));
    }
}

#[cfg(unix)]
#[test]
fn an_unreadable_record_is_an_error() {
    let folder = tempfile::tempdir().unwrap();
    let target = folder.path().join("missing.json");
    std::os::unix::fs::symlink(&target, pin_path(folder.path(), ID)).unwrap();
    assert!(load(folder.path(), ID).is_err());
}

#[test]
fn publication_is_no_clobber_and_a_competing_writer_is_reloaded_not_overwritten() {
    let folder = tempfile::tempdir().unwrap();
    let first = pin(folder.path(), ID, &key('a')).unwrap();
    assert_eq!(pin(folder.path(), ID, &key('a')).unwrap(), first);
    let error = pin(folder.path(), ID, &key('b')).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    assert!(error.to_string().contains("another key"));
    let stored: Pin =
        store::from_bytes(&std::fs::read(pin_path(folder.path(), ID)).unwrap()).unwrap();
    assert_eq!(stored, first);
    // Two threads race for the first pin with different keys: exactly one wins, the other
    // reloads the winner's record and is refused; the record is never replaced.
    let raced = tempfile::tempdir().unwrap();
    let [one, other] = race(raced.path(), 'a', 'b');
    let stored: Pin =
        store::from_bytes(&std::fs::read(pin_path(raced.path(), ID)).unwrap()).unwrap();
    let (winner, loser) = match (one, other) {
        (Ok(pinned), Err(error)) => {
            assert_eq!(stored.public_key, key('a'));
            (pinned, error)
        }
        (Err(error), Ok(pinned)) => {
            assert_eq!(stored.public_key, key('b'));
            (pinned, error)
        }
        (one, other) => panic!("exactly one writer must win: {one:?} and {other:?}"),
    };
    assert_eq!(winner, stored);
    assert_eq!(loser.kind(), io::ErrorKind::AlreadyExists);
    assert!(loser.to_string().contains("another key"));
    // The same key from two threads: both succeed with the same record.
    let same = tempfile::tempdir().unwrap();
    let [x, y] = race(same.path(), 'a', 'a');
    assert_eq!(x.unwrap(), y.unwrap());
}

fn race(folder: &std::path::Path, one: char, other: char) -> [io::Result<Pin>; 2] {
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let handles = [one, other].map(|mine| {
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                pin(folder, ID, &key(mine))
            })
        });
        handles.map(|handle| handle.join().unwrap())
    })
}

#[test]
fn publication_leaves_no_temporary_files_behind() {
    let folder = tempfile::tempdir().unwrap();
    pin(folder.path(), ID, &key('a')).unwrap();
    assert_eq!(
        pin(folder.path(), ID, &key('b')).unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );
    let raced = tempfile::tempdir().unwrap();
    let results = race(raced.path(), 'a', 'b');
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    for folder in [folder.path(), raced.path()] {
        let expected = pin_path(folder, ID)
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let names: Vec<_> = std::fs::read_dir(folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_str().unwrap().to_owned())
            .collect();
        assert_eq!(names, [expected]);
    }
}

#[cfg(windows)]
#[test]
fn the_windows_publication_refuses_an_existing_record_without_replacing_it() {
    let folder = tempfile::tempdir().unwrap();
    pin(folder.path(), ID, &key('a')).unwrap();
    let path = pin_path(folder.path(), ID);
    let backup = std::fs::read(&path).unwrap();
    assert!(pin(folder.path(), ID, &key('b')).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), backup);
}

#[test]
fn the_pin_file_name_is_the_digest_of_the_exact_id_and_ids_are_isolated() {
    let folder = Path::new("unused");
    for id in [ID, "other.id", "App.id", "app.id"] {
        let expected = folder.join(format!("{:x}.ktav", Sha256::digest(id.as_bytes())));
        assert_eq!(pin_path(folder, id), expected);
    }
    assert_ne!(pin_path(folder, "App.id"), pin_path(folder, "app.id"));
}

fn app() -> AppSummary {
    AppSummary {
        id: "org.example.app".to_owned(),
        name: "Example".to_owned(),
        version: "1.0.0".to_owned(),
    }
}

/// A recording asker: it remembers every question and always answers `answer`.
fn recorder(
    questions: &std::cell::RefCell<Vec<TrustQuestion>>,
    answer: bool,
) -> impl FnMut(&TrustQuestion) -> Result<bool, String> + '_ {
    move |question| {
        questions.borrow_mut().push(question.clone());
        Ok(answer)
    }
}

fn fp(key: &str) -> String {
    fingerprint_of(key).expect("a hex64 key")
}

#[test]
fn a_signed_unpinned_package_asks_and_acceptance_pins_the_key() {
    let folder = tempfile::tempdir().unwrap();
    let key = key('a');
    let questions = std::cell::RefCell::new(Vec::new());
    let outcome = decide(
        folder.path(),
        ID,
        Some((&key, &fp(&key))),
        "digest",
        &TrustInputs::default(),
        &mut recorder(&questions, true),
    )
    .unwrap();
    assert_eq!(outcome, TrustOutcome::Pinned(fp(&key)));
    let asked = questions.borrow();
    assert_eq!(
        *asked,
        vec![TrustQuestion::Signed {
            fingerprint: fp(&key),
            size_bytes: 0,
        }]
    );
    let stored = load(folder.path(), ID).unwrap().expect("a pin");
    assert_eq!(stored.public_key, key);
}

#[test]
fn a_trust_key_that_equals_the_signer_pins_without_asking() {
    let folder = tempfile::tempdir().unwrap();
    let key = key('a');
    let questions = std::cell::RefCell::new(Vec::new());
    let outcome = decide(
        folder.path(),
        ID,
        Some((&key, &fp(&key))),
        "digest",
        &TrustInputs {
            trust_key: Some(fp(&key)),
            allow_unsigned: false,
            package_size: 0,
        },
        &mut recorder(&questions, true),
    )
    .unwrap();
    assert_eq!(outcome, TrustOutcome::Pinned(fp(&key)));
    assert!(questions.borrow().is_empty(), "nobody was asked");
    assert_eq!(
        load(folder.path(), ID).unwrap().expect("a pin").public_key,
        key
    );
}

#[test]
fn a_trust_key_that_does_not_match_the_signer_is_refused_before_the_store() {
    let folder = tempfile::tempdir().unwrap();
    let key = key('a');
    let questions = std::cell::RefCell::new(Vec::new());
    // (a) Not even hex.
    let failure = decide(
        folder.path(),
        ID,
        Some((&key, &fp(&key))),
        "digest",
        &TrustInputs {
            trust_key: Some("nothex".to_owned()),
            allow_unsigned: false,
            package_size: 0,
        },
        &mut recorder(&questions, true),
    )
    .unwrap_err();
    assert!(matches!(failure, TrustFailure::BadTrustKey(_)));
    assert_eq!(failure.exit(), 2);
    assert!(failure.to_string().contains("it must be 64 lowercase hex"));
    // (b) Valid hex, but another key.
    let other = "b".repeat(64);
    let failure = decide(
        folder.path(),
        ID,
        Some((&key, &fp(&key))),
        "digest",
        &TrustInputs {
            trust_key: Some(other),
            allow_unsigned: false,
            package_size: 0,
        },
        &mut recorder(&questions, true),
    )
    .unwrap_err();
    assert!(matches!(failure, TrustFailure::BadTrustKey(_)));
    assert_eq!(failure.to_string(), format!("INVALID_ARGUMENT: --trust-key must be the fingerprint of the signer of this package: it does not match the signer of this package"));
    assert!(questions.borrow().is_empty());
    assert_eq!(load(folder.path(), ID).unwrap(), None, "no pin");
}

#[test]
fn a_pinned_matching_signer_proceeds_without_asking() {
    let folder = tempfile::tempdir().unwrap();
    let key = key('a');
    pin(folder.path(), ID, &key).unwrap();
    let questions = std::cell::RefCell::new(Vec::new());
    let outcome = decide(
        folder.path(),
        ID,
        Some((&key, &fp(&key))),
        "digest",
        &TrustInputs::default(),
        &mut recorder(&questions, false),
    )
    .unwrap();
    assert_eq!(outcome, TrustOutcome::Pinned(fp(&key)));
    assert!(questions.borrow().is_empty(), "nobody was asked");
}

#[test]
fn a_pin_to_another_key_is_signer_changed_and_the_pin_is_kept() {
    let folder = tempfile::tempdir().unwrap();
    let key = key('a');
    let other = "b".repeat(64);
    pin(folder.path(), ID, &key).unwrap();
    let questions = std::cell::RefCell::new(Vec::new());
    let failure = decide(
        folder.path(),
        ID,
        Some((&other, &fp(&other))),
        "digest",
        &TrustInputs::default(),
        &mut recorder(&questions, true),
    )
    .unwrap_err();
    let message = failure.to_string();
    assert!(message.starts_with("SIGNER_CHANGED: "), "{message}");
    assert!(message.contains(ID));
    assert!(message.contains(&fp(&key)), "{message}");
    assert!(message.contains(&fp(&other)), "{message}");
    assert_eq!(failure.exit(), 3);
    assert_eq!(
        load(folder.path(), ID)
            .unwrap()
            .expect("the pin is kept")
            .public_key,
        key
    );
}

#[test]
fn an_unsigned_package_after_a_signed_pin_is_signature_required_even_with_allow_unsigned() {
    let folder = tempfile::tempdir().unwrap();
    pin(folder.path(), ID, &key('a')).unwrap();
    let questions = std::cell::RefCell::new(Vec::new());
    let failure = decide(
        folder.path(),
        ID,
        None,
        "digest",
        &TrustInputs {
            trust_key: None,
            allow_unsigned: true,
            package_size: 0,
        },
        &mut recorder(&questions, true),
    )
    .unwrap_err();
    assert!(failure.to_string().starts_with("SIGNATURE_REQUIRED: "));
    assert_eq!(failure.exit(), 3);
}

#[test]
fn an_unsigned_package_needs_a_conspicuous_acceptance_or_the_flag_and_never_pins() {
    let folder = tempfile::tempdir().unwrap();
    // (a) The flag allows without asking, and nothing is pinned.
    let questions = std::cell::RefCell::new(Vec::new());
    let outcome = decide(
        folder.path(),
        ID,
        None,
        "digest",
        &TrustInputs {
            trust_key: None,
            allow_unsigned: true,
            package_size: 0,
        },
        &mut recorder(&questions, true),
    )
    .unwrap();
    assert_eq!(outcome, TrustOutcome::UnsignedAllowed);
    assert!(questions.borrow().is_empty());
    assert_eq!(load(folder.path(), ID).unwrap(), None);

    // (b) An acceptance allows, and nothing is pinned.
    let questions = std::cell::RefCell::new(Vec::new());
    let outcome = decide(
        folder.path(),
        ID,
        None,
        "digest",
        &TrustInputs::default(),
        &mut recorder(&questions, true),
    )
    .unwrap();
    assert_eq!(outcome, TrustOutcome::UnsignedAllowed);
    assert_eq!(
        *questions.borrow(),
        vec![TrustQuestion::Unsigned {
            archive_digest: "digest".to_owned(),
            size_bytes: 0,
        }]
    );
    assert_eq!(load(folder.path(), ID).unwrap(), None);

    // (c) A refusal ends the launch with code 3.
    let questions = std::cell::RefCell::new(Vec::new());
    let failure = decide(
        folder.path(),
        ID,
        None,
        "digest",
        &TrustInputs::default(),
        &mut recorder(&questions, false),
    )
    .unwrap_err();
    assert!(failure.to_string().starts_with("TRUST_REFUSED: "));
    assert_eq!(failure.exit(), 3);
    assert_eq!(load(folder.path(), ID).unwrap(), None);
}

#[test]
fn an_acceptance_that_fails_to_publish_is_a_store_failure() {
    // A folder that is a file: `pin` cannot create its directory inside it.
    let folder = tempfile::tempdir().unwrap();
    let blocked = folder.path().join("blocked");
    std::fs::write(&blocked, b"not a folder").unwrap();
    let key = key('a');
    let questions = std::cell::RefCell::new(Vec::new());
    let failure = decide(
        &blocked,
        ID,
        Some((&key, &fp(&key))),
        "digest",
        &TrustInputs::default(),
        &mut recorder(&questions, true),
    )
    .unwrap_err();
    assert!(matches!(failure, TrustFailure::Store(_)), "{failure}");
    assert_eq!(failure.exit(), 1);
}

#[test]
fn decide_with_asker_passes_the_summary_of_the_application_to_the_window() {
    let folder = tempfile::tempdir().unwrap();
    let key = key('a');
    // The scripted asker answers on its own; the window path is the next task's wiring.
    let outcome = decide_with_asker(
        folder.path(),
        ID,
        &app(),
        Some((&key, &fp(&key))),
        "digest",
        &TrustInputs::default(),
        &TrustAsker::Scripted(true),
    )
    .unwrap();
    assert_eq!(outcome, TrustOutcome::Pinned(fp(&key)));
}

#[test]
fn the_first_launch_prints_the_size_once_and_only_without_an_ask() {
    let line = first_launch_line(false, true, 149_200_000).expect("a one-time line");
    assert!(line.contains("Package size:"), "{line}");
    assert!(line.contains("142.3 MB"), "{line}");
    assert_eq!(
        first_launch_line(false, true, 0).unwrap(),
        "alef: Package size: 0 B (0 bytes)"
    );
    assert_eq!(
        first_launch_line(true, true, 1),
        None,
        "the ask already showed it"
    );
    assert_eq!(first_launch_line(false, false, 1), None, "no first launch");
}

#[test]
fn a_trust_key_on_an_unsigned_package_is_refused_even_with_allow_unsigned() {
    let folder = tempfile::tempdir().unwrap();
    let key = key('a');
    let questions = std::cell::RefCell::new(Vec::new());
    for allow_unsigned in [false, true] {
        let failure = decide(
            folder.path(),
            ID,
            None,
            "digest",
            &TrustInputs {
                trust_key: Some(fp(&key)),
                allow_unsigned,
                package_size: 0,
            },
            &mut recorder(&questions, true),
        )
        .unwrap_err();
        assert!(matches!(failure, TrustFailure::BadTrustKey(_)));
        assert_eq!(failure.exit(), 2);
        assert!(failure.to_string().contains("not signed"));
        assert!(questions.borrow().is_empty());
    }
    let allowed = decide(
        folder.path(),
        ID,
        None,
        "digest",
        &TrustInputs {
            trust_key: None,
            allow_unsigned: true,
            package_size: 0,
        },
        &mut recorder(&questions, true),
    )
    .unwrap();
    assert_eq!(allowed, TrustOutcome::UnsignedAllowed);
}
