//! Regressions for independently verified release-audit appendix findings.
use super::*;

#[test]
fn appendix_startup_cleans_only_abandoned_index_staging_files() {
    for base_name in ["wodenbase-bin", "audit.custom-bin"] {
        let root = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
        let mut config = super::tests::test_config(root.path());
        config.base_name = base_name.into();
        let manager = BinlogSourceManager::open(root.path().to_path_buf(), config.clone()).unwrap();
        manager.rotate().unwrap();
        let dir = root.path().join("binlog");
        let index = dir.join(format!("{base_name}.index"));
        let contents = fs::read(&index).unwrap();
        let logs = manager.binary_logs().unwrap().len();
        drop(manager);

        let abandoned = [
            dir.join(format!("{base_name}.index.tmp.7.0.tmp")),
            dir.join(format!("{base_name}.index.tmp.42.18446744073709551615.tmp")),
        ];
        for path in &abandoned {
            fs::write(path, b"partially written index\n").unwrap();
        }
        let unrelated = [
            dir.join(format!("{base_name}.index.tmp")),
            dir.join(format!("{base_name}.index.tmp.manual.tmp")),
            dir.join(format!("{base_name}.index.tmp.pid.1.tmp")),
            dir.join(format!("{base_name}.index.tmp.0.1.tmp")),
            dir.join(format!("{base_name}.index.tmp.1.2.tmp.backup")),
            dir.join("other-bin.index.tmp.1.2.tmp"),
            dir.join("manifest.json.tmp.1.2.tmp"),
        ];
        for path in &unrelated {
            fs::write(path, b"preserve").unwrap();
        }
        let directory = dir.join(format!("{base_name}.index.tmp.10.2.tmp"));
        fs::create_dir(&directory).unwrap();
        #[cfg(unix)]
        let link = {
            let link = dir.join(format!("{base_name}.index.tmp.10.3.tmp"));
            std::os::unix::fs::symlink(&unrelated[0], &link).unwrap();
            link
        };
        let reopened = BinlogSourceManager::open(root.path().to_path_buf(), config).unwrap();
        for path in &abandoned {
            assert!(
                !path.exists(),
                "abandoned index staging file survived: {}",
                path.display()
            );
        }
        assert_eq!(fs::read(&index).unwrap(), contents);
        assert_eq!(reopened.binary_logs().unwrap().len(), logs);
        for path in &unrelated {
            assert_eq!(fs::read(path).unwrap(), b"preserve");
        }
        assert!(directory.is_dir());
        #[cfg(unix)]
        assert!(fs::symlink_metadata(link).unwrap().file_type().is_symlink());
        reopened.rotate().unwrap();
        assert_eq!(reopened.binary_logs().unwrap().len(), logs + 1);
    }
}

#[test]
fn appendix_index_staging_cannot_authorize_corrupt_history() {
    let root = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let config = super::tests::test_config(root.path());
    let manager = BinlogSourceManager::open(root.path().to_path_buf(), config.clone()).unwrap();
    manager.rotate().unwrap();
    let index = manager.index_path.clone();
    let original = fs::read(&index).unwrap();
    drop(manager);
    let staging = index.with_extension("index.tmp.12.34.tmp");
    fs::write(&staging, original).unwrap();
    fs::write(&index, b"corrupt/incomplete").unwrap();
    assert!(BinlogSourceManager::open(root.path().to_path_buf(), config).is_err());
    assert_eq!(fs::read(&index).unwrap(), b"corrupt/incomplete");
    assert!(
        staging.exists(),
        "failed admission must preserve recovery evidence"
    );
}
