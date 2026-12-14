use bubblepaw_runner::artifacts::ArtifactStore;
use std::fs;
use uuid::Uuid;

#[test]
fn captures_are_session_owned_immutable_validated_and_survive_restart() {
    let root = tempfile::tempdir().unwrap();
    let (ws, dir) = (root.path().join("workspace"), root.path().join("artifacts"));
    fs::create_dir(&ws).unwrap();
    fs::write(ws.join("answer.txt"), b"first version").unwrap();
    let sess = Uuid::new_v4().to_string();
    let art = ArtifactStore::new(&ws, &dir)
        .unwrap()
        .capture(&sess, "answer.txt", Some("report\r\n\";../../a.txt"), false)
        .unwrap();
    assert!(!art.name.contains(['\r', '\n', '"', ';', '/', '\\']));
    fs::write(ws.join("answer.txt"), b"changed").unwrap();
    let store = ArtifactStore::new(&ws, &dir).unwrap();
    let (saved, bytes) = store.read(&sess, &art.id).unwrap();
    assert!(saved == art && bytes == b"first version");
    assert!(
        store.read(&Uuid::new_v4().to_string(), &art.id).is_err()
            && store.read(&sess, "../../answer").is_err()
    );

    fs::write(root.path().join("outside.txt"), b"outside").unwrap();
    fs::write(
        ws.join("active.svg"),
        b"<svg><script>alert(1)</script></svg>",
    )
    .unwrap();
    fs::File::create(ws.join("large.bin"))
        .unwrap()
        .set_len(16 * 1024 * 1024 + 1)
        .unwrap();
    for (p, img) in [
        ("../outside.txt", false),
        ("large.bin", false),
        ("active.svg", true),
    ] {
        assert!(store.capture(&sess, p, None, img).is_err());
    }
    assert_eq!(
        store
            .capture(&sess, "active.svg", None, false)
            .unwrap()
            .mime,
        "application/octet-stream"
    );
}

#[test]
fn reads_revalidate_image_data_and_untrusted_metadata() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("image.png"), b"\x89PNG\r\n\x1a\nfixture").unwrap();
    let dir = root.path().join("artifacts");
    let store = ArtifactStore::new(root.path(), &dir).unwrap();
    let sess = Uuid::new_v4().to_string();
    let art = store.capture(&sess, "image.png", None, true).unwrap();
    let sidecar = dir.join(&sess).join(format!("{}.json", art.id));
    let bin = dir.join(&sess).join(format!("{}.bin", art.id));
    for (field, val) in [("name", "evil\r\nheader"), ("path", "../../outside")] {
        let mut v = serde_json::to_value(&art).unwrap();
        v[field] = serde_json::json!(val);
        fs::write(&sidecar, serde_json::to_vec(&v).unwrap()).unwrap();
        assert!(store.read(&sess, &art.id).is_err());
    }
    fs::write(&sidecar, serde_json::to_vec(&art).unwrap()).unwrap();
    fs::write(&bin, b"<html>unsafe</html>").unwrap();
    assert!(store.read(&sess, &art.id).is_err());
    fs::File::create(&sidecar).unwrap().set_len(4097).unwrap();
    assert!(store.read(&sess, &art.id).is_err());
}

#[cfg(unix)]
#[test]
fn rejects_symlink_escape_from_workspace_and_storage() {
    use std::os::unix::fs::symlink;
    let root = tempfile::tempdir().unwrap();
    let ws = root.path().join("workspace");
    fs::create_dir(&ws).unwrap();
    fs::write(root.path().join("outside"), b"outside").unwrap();
    symlink(root.path().join("outside"), ws.join("escape")).unwrap();
    let dir = root.path().join("artifacts");
    let store = ArtifactStore::new(&ws, &dir).unwrap();
    let sess = Uuid::new_v4().to_string();
    assert!(store.capture(&sess, "escape", None, false).is_err());
    symlink(&ws, dir.join(&sess)).unwrap();
    assert!(
        store.capture(&sess, "escape", None, false).is_err()
            && store.read(&sess, &Uuid::new_v4().to_string()).is_err()
    );
}
