use moliu_collector::package::{expected_image, verify_pair};
use ring::{
    rand::SystemRandom,
    signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair},
};
use sha2::{Digest, Sha256};
use std::{fs, path::PathBuf, process::Command};

struct Fixture(PathBuf);
impl Fixture {
    fn new(test: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("moliu-{test}-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
    fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, bytes).unwrap();
        path
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        for entry in fs::read_dir(&self.0).unwrap().flatten() {
            fs::remove_file(entry.path()).unwrap();
        }
        fs::remove_dir(&self.0).unwrap();
    }
}

fn publisher() -> EcdsaKeyPair {
    let rng = SystemRandom::new();
    let alg = &ECDSA_P256_SHA256_FIXED_SIGNING;
    let pk = EcdsaKeyPair::generate_pkcs8(alg, &rng).unwrap();
    EcdsaKeyPair::from_pkcs8(alg, pk.as_ref(), &rng).unwrap()
}
fn sign(key: &EcdsaKeyPair, ui: &str, collector: &[u8]) -> Vec<u8> {
    let mut file = ui.as_bytes().to_vec();
    file.extend_from_slice(&Sha256::digest(collector));
    file.extend_from_slice(key.public_key().as_ref());
    file.extend_from_slice(b"Moliu.Release.v1");
    let sig = key.sign(&SystemRandom::new(), &file).unwrap();
    file.extend_from_slice(sig.as_ref());
    file
}

#[test]
fn new_ui_from_same_publisher_reuses_the_exact_authorized_collector() {
    let tmp = Fixture::new("upgrade");
    let key = publisher();
    let core = fs::read(env!("CARGO_BIN_EXE_Collector")).unwrap();
    let first = tmp.file("v1.exe", &sign(&key, "旧界面", &core));
    let next = tmp.file("v2.exe", &sign(&key, "不同的主程序、设置和版本号", &core));
    let approved = expected_image(&core, &first).unwrap();
    let saved = tmp.file("Collector.exe", &approved);
    assert_eq!(approved, expected_image(&core, &next).unwrap());
    verify_pair(&saved, &first).unwrap();
    verify_pair(&saved, &next).unwrap();
    // 测试目录里的副本没有获得系统授权。即使传入本进程 PID，也必须在开启采集前拒绝。
    assert_eq!(
        Command::new(&saved)
            .arg("--etw-auto")
            .arg(std::process::id().to_string())
            .status()
            .unwrap()
            .code(),
        Some(1)
    );
    assert_eq!(
        Command::new(&saved)
            .args(["--etw-enable", "123"])
            .status()
            .unwrap()
            .code(),
        Some(2)
    );
}

#[test]
fn different_core_signer_or_tampering_cannot_reuse_an_approval() {
    let tmp = Fixture::new("reject");
    let key = publisher();
    let ui = sign(&key, "main", b"core1");
    let app = tmp.file("ui.exe", &ui);
    let mut image = expected_image(b"core1", &app).unwrap();
    let saved = tmp.file("collector", &image);
    let other = tmp.file("wrong-key", &sign(&publisher(), "main", b"core1"));
    assert_ne!(image, expected_image(b"core1", &other).unwrap());
    assert!(verify_pair(&saved, &other).is_err());
    let upgrade = tmp.file("new-core", &sign(&key, "main", b"core2"));
    assert_ne!(image, expected_image(b"core2", &upgrade).unwrap());
    assert!(verify_pair(&saved, &upgrade).is_err());
    assert!(expected_image(b"core2", &app).is_err());
    for index in [0, ui.len() - 1, ui.len() - 70] {
        let mut bad = ui.clone();
        bad[index] ^= 1;
        let bad = tmp.file("damaged", &bad);
        assert!(verify_pair(&saved, &bad).is_err());
    }
    for data in [&ui[..5], &ui[..ui.len() - 1], b"another client"] {
        assert!(verify_pair(&saved, &tmp.file("untrusted", data)).is_err());
    }
    image[0] ^= 1;
    assert!(verify_pair(&tmp.file("altered-core", &image), &app).is_err());
}

#[test]
fn unsigned_development_builds_are_pinned_to_exact_bytes() {
    let tmp = Fixture::new("unsigned");
    let first = tmp.file("client", b"unsigned");
    let second = tmp.file("client2", b"modified");
    let original = expected_image(b"core", &first).unwrap();
    let saved = tmp.file("collector", &original);
    assert_ne!(original, expected_image(b"core", &second).unwrap());
    verify_pair(&saved, &first).unwrap();
    assert!(verify_pair(&saved, &second).is_err());
    assert!(verify_pair(&tmp.file("v020", b"unsigned"), &first).is_err());
}
