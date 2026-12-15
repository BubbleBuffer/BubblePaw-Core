use super::*;

use std::num::NonZeroU32;

use serde_json::{Value, json};

const FIXTURE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/device-keys-contract.json"
));
const PASSPHRASE: &str = "correct horse battery staple";
const CREATED: &str = "2026-10-13T09:30:00Z";

/// Random entropy that fails on purpose: `fail_after` successful fills (zeros), then errors.
struct FailAfter(usize);

impl RngCore for FailAfter {
    fn next_u32(&mut self) -> u32 {
        let mut bytes = [0u8; 4];
        self.fill_bytes(&mut bytes);
        u32::from_le_bytes(bytes)
    }

    fn next_u64(&mut self) -> u64 {
        let mut bytes = [0u8; 8];
        self.fill_bytes(&mut bytes);
        u64::from_le_bytes(bytes)
    }

    fn fill_bytes(&mut self, dest: &mut [u8]) {
        self.try_fill_bytes(dest).expect("test RNG failed");
    }

    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), rand_core::Error> {
        if self.0 == 0 {
            return Err(rand_core::Error::from(
                NonZeroU32::new(0x8000_0001).unwrap(),
            ));
        }
        self.0 -= 1;
        dest.fill(0);
        Ok(())
    }
}

fn fixture() -> Value {
    serde_json::from_str(FIXTURE).expect("fixture parses")
}

fn unhex(value: &str) -> Vec<u8> {
    (0..value.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&value[i..i + 2], 16).expect("hex"))
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn seed_of(seed_hex: &str) -> [u8; 32] {
    unhex(seed_hex).try_into().expect("32-byte seed")
}

fn str_of(value: &Value) -> &str {
    value.as_str().expect("string")
}

/// Fixture file with one top-level field replaced.
fn with_field(file: &Value, key: &str, value: Value) -> String {
    let mut file = file.clone();
    file[key] = value;
    file.to_string()
}

fn without_field(file: &Value, key: &str) -> String {
    let mut file = file.clone();
    file.as_object_mut().expect("object").remove(key);
    file.to_string()
}

fn parse_error(text: &str) -> DeviceKeyError {
    match KeyFile::parse(text) {
        Ok(_) => panic!("parse should fail"),
        Err(error) => error,
    }
}

fn plain_file() -> Value {
    fixture()["keyFiles"]["plain"]["file"].clone()
}

fn protected_file() -> Value {
    fixture()["keyFiles"]["passphrase"]["file"].clone()
}

#[test]
fn plain_and_protected_fixtures_unlock_verify_kdf_aad_and_round_trip() {
    let file = plain_file();
    let key_file = KeyFile::parse(&file.to_string()).expect("plain fixture");
    assert!(!key_file.is_protected());
    assert_eq!(key_file.id().to_string(), str_of(&file["id"]));
    assert_eq!(key_file.label(), "PC test");
    assert_eq!(key_file.created(), CREATED);
    let seed = fixture()["keyFiles"]["plain"]["seedHex"].clone();
    let signing = key_file.unlock(None).expect("plain unlock");
    assert_eq!(signing.to_bytes(), seed_of(str_of(&seed)));
    let json = key_file.to_json().expect("serialize");
    assert_eq!(serde_json::from_str::<Value>(&json).expect("json"), file);
    assert!(json.starts_with("{\n  \"format\": \"bubblebuffer-device-key\",\n  \"version\": 1,\n"));
    assert!(!json.ends_with('\n'));
    let again = KeyFile::parse(&json).expect("reparse");
    assert_eq!(again.to_json().expect("serialize again"), json);
    assert!(matches!(
        key_file.unlock(Some(PASSPHRASE)),
        Err(DeviceKeyError::PassphraseNotAccepted)
    ));
    let plain_debug = format!("{key_file:?}");
    let raw_seed = signing.to_bytes();
    assert!(plain_debug.contains(&key_file.id().to_string()));
    assert!(!plain_debug.contains(&hex(&raw_seed)));
    assert!(!plain_debug.contains(&b64(&raw_seed)));

    // Protected fixture: KDF, canonical AAD (with quotes and non-ASCII), AEAD seal, unlock, debug.
    let vector = fixture()["keyFiles"]["passphrase"].clone();
    let protected = KeyFile::parse(&vector["file"].to_string()).expect("protected fixture");
    assert!(protected.is_protected());
    assert_eq!(protected.label(), "Viewer \"test\" café");
    let Protection::Protected {
        salt,
        nonce,
        sealed,
    } = &protected.protection
    else {
        panic!("expected protected file");
    };
    let kdf_key = derive_kdf_key(PASSPHRASE, salt).expect("argon2");
    assert_eq!(hex(&kdf_key[..]), str_of(&vector["kdfKeyHex"]));
    let aad = aad_bytes(
        &protected.id_text,
        &protected.label,
        &protected.created,
        &protected.public,
        salt,
    );
    let aad_utf8 = String::from_utf8(aad.clone()).expect("utf8");
    assert_eq!(aad_utf8, str_of(&vector["aadUtf8"]));
    assert_eq!(hex(&aad), str_of(&vector["aadHex"]));
    assert!(aad_utf8.contains(r#""label":"Viewer \"test\" café""#));
    assert!(aad_utf8.starts_with(r#"{"aead":{"alg":"aes-256-gcm"},"created":"#));
    let seed = Zeroizing::new(seed_of(str_of(&vector["seedHex"])));
    let recomputed = seal_seed(&kdf_key, nonce, &aad, &seed).expect("deterministic seal");
    assert_eq!(&recomputed, sealed);
    assert_eq!(b64(&recomputed), str_of(&vector["file"]["private"]));
    assert_eq!(
        protected
            .unlock(Some(PASSPHRASE))
            .expect("unlock")
            .to_bytes(),
        *seed
    );
    assert!(matches!(
        protected.unlock(None),
        Err(DeviceKeyError::PassphraseRequired)
    ));

    let debug = format!("{protected:?}");
    assert!(debug.contains("protected: true"));
    assert!(!debug.contains("salt"));
    let protected_json = protected.to_json().expect("json");
    assert_eq!(
        KeyFile::parse(&protected_json)
            .expect("reparse")
            .to_json()
            .expect("json"),
        protected_json
    );
}

#[test]
fn protected_failures_tampered_id_and_mismatched_seed_are_rejected() {
    let failures = fixture()["keyFiles"]["failures"].clone();
    assert_eq!(failures[0]["name"], "wrong-passphrase");
    assert_eq!(failures[1]["name"], "tampered-aad");
    for idx in [0, 1] {
        let parsed =
            KeyFile::parse(&failures[idx]["file"].to_string()).expect("structurally valid");
        assert!(matches!(
            parsed.unlock(Some(str_of(&failures[idx]["passphrase"]))),
            Err(DeviceKeyError::AuthenticationFailed)
        ));
    }

    let plain = plain_file();
    let alternate = str_of(&plain["id"]).to_lowercase().replace('-', "");
    let parsed = KeyFile::parse(&with_field(&plain, "id", json!(alternate))).expect("ID aliases");
    assert_eq!(parsed.id().to_string(), str_of(&plain["id"]));
    let serialized: Value = serde_json::from_str(&parsed.to_json().unwrap()).unwrap();
    assert_eq!(serialized["id"], alternate);

    let protected = protected_file();
    let tampered = KeyFile::parse(&with_field(
        &protected,
        "id",
        json!(str_of(&protected["id"]).to_lowercase()),
    ))
    .unwrap();
    assert!(matches!(
        tampered.unlock(Some(PASSPHRASE)),
        Err(DeviceKeyError::AuthenticationFailed)
    ));

    let vector = fixture()["keyFiles"]["passphrase"].clone();
    let file = KeyFile::parse(&vector["file"].to_string()).expect("protected fixture");
    let Protection::Protected { salt, nonce, .. } = &file.protection else {
        panic!("expected protected file");
    };
    let pc_seed = Zeroizing::new(seed_of(str_of(&fixture()["ids"][1]["seedHex"])));
    let kdf_key = derive_kdf_key(PASSPHRASE, salt).expect("argon2");
    let aad = aad_bytes(
        &file.id_text,
        &file.label,
        &file.created,
        &file.public,
        salt,
    );
    let sealed = seal_seed(&kdf_key, nonce, &aad, &pc_seed).expect("seal");
    let forged = KeyFile {
        id: file.id,
        id_text: file.id_text.clone(),
        label: file.label.clone(),
        created: file.created.clone(),
        public: file.public,
        protection: Protection::Protected {
            salt: *salt,
            nonce: *nonce,
            sealed,
        },
    };
    assert!(matches!(
        forged.unlock(Some(PASSPHRASE)),
        Err(DeviceKeyError::PublicKeyMismatch)
    ));
}

#[test]
fn create_rewrap_entropy_failures_and_edge_strings() {
    let plain = KeyFile::create("Pixel 8", CREATED, None).expect("create plain");
    assert!(!plain.is_protected());
    assert_eq!(plain.label(), "Pixel 8");
    let signing = plain.unlock(None).expect("unlock plain");
    assert_eq!(signing.verifying_key().to_bytes(), *plain.public_key());
    assert_eq!(plain.id(), DeviceId::from_public_key(plain.public_key()));
    let parsed = KeyFile::parse(&plain.to_json().expect("json")).expect("parse plain");
    assert_eq!(parsed.id(), plain.id());
    assert_eq!(parsed.created(), CREATED);
    assert_eq!(
        parsed.unlock(None).expect("unlock parsed").to_bytes(),
        signing.to_bytes()
    );

    let protected = KeyFile::create("Viewer", CREATED, Some(PASSPHRASE)).expect("create protected");
    assert!(protected.is_protected());
    let json = protected.to_json().expect("json");
    assert!(json.contains("\"alg\": \"argon2id\"") && json.contains("\"alg\": \"aes-256-gcm\""));
    let parsed = KeyFile::parse(&json).expect("parse protected");
    assert_eq!(parsed.id(), protected.id());
    let unlocked = parsed.unlock(Some(PASSPHRASE)).expect("unlock protected");
    assert_eq!(unlocked.verifying_key().to_bytes(), *protected.public_key());
    assert!(matches!(
        parsed.unlock(Some("wrong passphrase")),
        Err(DeviceKeyError::AuthenticationFailed)
    ));
    assert!(matches!(
        parsed.unlock(None),
        Err(DeviceKeyError::PassphraseRequired)
    ));

    let protection = |file: &KeyFile| match &file.protection {
        Protection::Protected {
            salt,
            nonce,
            sealed,
        } => (*salt, *nonce, sealed.clone()),
        Protection::Plain { .. } => panic!("expected protected file"),
    };
    let (salt0, nonce0, sealed0) = protection(&protected);
    let seed = protected
        .unlock(Some(PASSPHRASE))
        .expect("unlock")
        .to_bytes();
    let first = protected
        .rewrap(Some(PASSPHRASE), Some(PASSPHRASE))
        .expect("rewrap");
    let second = protected
        .rewrap(Some(PASSPHRASE), Some(PASSPHRASE))
        .expect("rewrap");
    for rewrapped in [&first, &second] {
        assert_eq!(rewrapped.id(), protected.id());
        assert_eq!(rewrapped.public_key(), protected.public_key());
        assert_eq!(rewrapped.label(), "Viewer");
        assert_eq!(rewrapped.created(), CREATED);
        assert_eq!(
            rewrapped
                .unlock(Some(PASSPHRASE))
                .expect("unlock")
                .to_bytes(),
            seed
        );
    }
    let (salt1, nonce1, sealed1) = protection(&first);
    let (salt2, nonce2, sealed2) = protection(&second);
    assert_ne!(salt1, salt0);
    assert_ne!(nonce1, nonce0);
    assert_ne!(sealed1, sealed0);
    assert_ne!(salt1, salt2);
    assert_ne!(nonce1, nonce2);
    assert_ne!(sealed1, sealed2);

    let exported = protected
        .rewrap(Some(PASSPHRASE), None)
        .expect("export plain");
    assert!(!exported.is_protected());
    assert_eq!(
        exported.unlock(None).expect("plain unlock").to_bytes(),
        seed
    );
    let reprotected = exported
        .rewrap(None, Some("second passphrase"))
        .expect("re-protect");
    assert!(reprotected.is_protected());
    assert_eq!(
        reprotected
            .unlock(Some("second passphrase"))
            .expect("unlock")
            .to_bytes(),
        seed
    );
    assert!(matches!(
        reprotected.unlock(Some(PASSPHRASE)),
        Err(DeviceKeyError::AuthenticationFailed)
    ));
    assert!(matches!(
        protected.rewrap(Some("wrong passphrase"), None),
        Err(DeviceKeyError::AuthenticationFailed)
    ));

    // Entropy failures must surface, never be ignored.
    assert!(matches!(
        KeyFile::create_with_rng(&mut FailAfter(0), "Pixel", CREATED, None),
        Err(DeviceKeyError::Entropy)
    ));
    assert!(matches!(
        KeyFile::create_with_rng(&mut FailAfter(0), "Pixel", CREATED, Some(PASSPHRASE)),
        Err(DeviceKeyError::Entropy)
    ));
    assert!(matches!(
        KeyFile::create_with_rng(&mut FailAfter(1), "Pixel", CREATED, Some(PASSPHRASE)),
        Err(DeviceKeyError::Entropy)
    ));
    let entropy_plain = KeyFile::create("Pixel", CREATED, None).expect("create");
    assert!(matches!(
        entropy_plain.rewrap_with_rng(&mut FailAfter(0), None, Some(PASSPHRASE)),
        Err(DeviceKeyError::Entropy)
    ));

    // Edge strings (20k label, control/NUL/non-ASCII, empty created/passphrase).
    let label = format!("{}\n\t\u{0}café \u{1f600}", "x".repeat(20_000));
    let edge_plain = KeyFile::create(&label, "", None).unwrap();
    let edge_parsed = KeyFile::parse(&edge_plain.to_json().unwrap()).unwrap();
    assert_eq!(edge_parsed.label(), label);
    assert_eq!(edge_parsed.created(), "");
    for passphrase in ["", "päss\u{0}\u{1f600}"] {
        let edge_protected = edge_plain.rewrap(None, Some(passphrase)).unwrap();
        let edge_parsed = KeyFile::parse(&edge_protected.to_json().unwrap()).unwrap();
        assert!(edge_parsed.is_protected());
        assert_eq!(edge_parsed.label(), label);
        assert_eq!(
            edge_parsed.unlock(Some(passphrase)).unwrap().to_bytes(),
            edge_plain.unlock(None).unwrap().to_bytes()
        );
    }
}

#[test]
fn parse_rejects_invalid_schema_encodings_and_protection_downgrades() {
    let file = plain_file();
    let viewer_public = fixture()["ids"][0]["public"].clone();
    let viewer_id = fixture()["ids"][0]["id"].clone();
    assert!(matches!(
        parse_error(&with_field(&file, "public", viewer_public)),
        DeviceKeyError::PublicKeyMismatch
    ));
    assert!(matches!(
        parse_error(&with_field(&file, "id", viewer_id)),
        DeviceKeyError::IdMismatch
    ));
    assert!(matches!(
        parse_error(&with_field(&file, "id", json!("bad"))),
        DeviceKeyError::InvalidId
    ));
    assert!(matches!(
        parse_error(&with_field(&file, "format", json!("other-device-key"))),
        DeviceKeyError::UnsupportedFormat
    ));
    assert!(matches!(
        parse_error(&with_field(&file, "format", json!("other-format"))),
        DeviceKeyError::UnsupportedFormat
    ));
    assert!(matches!(
        parse_error(&with_field(&file, "version", json!(2))),
        DeviceKeyError::UnsupportedVersion
    ));
    assert!(matches!(
        parse_error(&with_field(&file, "version", json!("1"))),
        DeviceKeyError::InvalidField("version")
    ));
    assert!(matches!(
        parse_error(&with_field(&file, "type", json!("rsa"))),
        DeviceKeyError::UnsupportedType
    ));
    assert!(matches!(
        parse_error(&without_field(&file, "format")),
        DeviceKeyError::MissingField("format")
    ));

    let public = str_of(&file["public"]).to_owned();
    let private = str_of(&file["private"]).to_owned();
    assert!(!private.is_empty());
    assert!(matches!(
        parse_error(&with_field(&file, "public", json!(b64(&[0u8; 31])))),
        DeviceKeyError::InvalidLength("public")
    ));
    assert!(matches!(
        parse_error(&with_field(&file, "public", json!(format!("{public}=")))),
        DeviceKeyError::InvalidEncoding("public")
    ));
    assert!(matches!(
        parse_error(&with_field(
            &file,
            "public",
            json!(format!("+{}", &public[1..]))
        )),
        DeviceKeyError::InvalidEncoding("public")
    ));
    // Last character of 32 bytes carries two unused bits: changing bit 0 keeps the decoded bytes.
    let alphabet = std::str::from_utf8(BASE64URL).expect("ascii");
    let last = public.chars().last().expect("non-empty");
    let index = alphabet.find(last).expect("alphabet");
    let mut non_canonical = public.clone();
    non_canonical.pop();
    non_canonical.push(alphabet.as_bytes()[index ^ 1] as char);
    assert!(matches!(
        parse_error(&with_field(&file, "public", json!(non_canonical))),
        DeviceKeyError::InvalidEncoding("public")
    ));
    assert!(matches!(
        parse_error(&with_field(&file, "private", json!(b64(&[7u8; 31])))),
        DeviceKeyError::InvalidLength("private")
    ));
    assert!(matches!(
        parse_error(&with_field(&file, "private", json!(b64(&[7u8; 48])))),
        DeviceKeyError::InvalidLength("private")
    ));

    let protected = protected_file();
    assert!(matches!(
        parse_error(&with_field(&protected, "private", json!(b64(&[7u8; 32])))),
        DeviceKeyError::InvalidLength("private")
    ));
    let mut short_salt = protected.clone();
    short_salt["kdf"]["salt"] = json!(b64(&[1u8; 15]));
    assert!(matches!(
        parse_error(&short_salt.to_string()),
        DeviceKeyError::InvalidLength("kdf.salt")
    ));
    let mut short_nonce = protected.clone();
    short_nonce["aead"]["nonce"] = json!(b64(&[1u8; 11]));
    assert!(matches!(
        parse_error(&short_nonce.to_string()),
        DeviceKeyError::InvalidLength("aead.nonce")
    ));
    let mut padded_salt = protected.clone();
    padded_salt["kdf"]["salt"] = json!(format!("{}==", str_of(&protected["kdf"]["salt"])));
    assert!(matches!(
        parse_error(&padded_salt.to_string()),
        DeviceKeyError::InvalidEncoding("kdf.salt")
    ));

    let mut kdf_only = protected.clone();
    kdf_only["aead"] = Value::Null;
    assert!(matches!(
        parse_error(&kdf_only.to_string()),
        DeviceKeyError::IncompleteProtection
    ));
    let mut aead_only = protected.clone();
    aead_only["kdf"] = Value::Null;
    assert!(matches!(
        parse_error(&aead_only.to_string()),
        DeviceKeyError::IncompleteProtection
    ));
    let mut missing_aead = protected.clone();
    missing_aead.as_object_mut().expect("object").remove("aead");
    assert!(matches!(
        parse_error(&missing_aead.to_string()),
        DeviceKeyError::MissingField("aead")
    ));

    let mut argon2i = protected.clone();
    argon2i["kdf"]["alg"] = json!("argon2i");
    assert!(matches!(
        parse_error(&argon2i.to_string()),
        DeviceKeyError::UnsupportedKdf
    ));
    let mut weaker = protected.clone();
    weaker["kdf"]["m"] = json!(32768);
    assert!(matches!(
        parse_error(&weaker.to_string()),
        DeviceKeyError::UnsupportedKdf
    ));
    let mut fewer_passes = protected.clone();
    fewer_passes["kdf"]["t"] = json!(2);
    assert!(matches!(
        parse_error(&fewer_passes.to_string()),
        DeviceKeyError::UnsupportedKdf
    ));
    let mut more_lanes = protected.clone();
    more_lanes["kdf"]["p"] = json!(2);
    assert!(matches!(
        parse_error(&more_lanes.to_string()),
        DeviceKeyError::UnsupportedKdf
    ));
    let mut aes128 = protected.clone();
    aes128["aead"]["alg"] = json!("aes-128-gcm");
    assert!(matches!(
        parse_error(&aes128.to_string()),
        DeviceKeyError::UnsupportedAead
    ));
    let mut no_salt = protected.clone();
    no_salt["kdf"]
        .as_object_mut()
        .expect("object")
        .remove("salt");
    assert!(matches!(
        parse_error(&no_salt.to_string()),
        DeviceKeyError::MissingField("kdf.salt")
    ));
    let mut extra_kdf = protected.clone();
    extra_kdf["kdf"]["extra"] = json!(1);
    assert!(matches!(
        parse_error(&extra_kdf.to_string()),
        DeviceKeyError::UnknownField(ref f) if f == "kdf.extra"
    ));
    assert!(matches!(
        parse_error(&with_field(&protected, "extra", json!("x"))),
        DeviceKeyError::UnknownField(ref f) if f == "extra"
    ));
}

#[test]
fn parse_rejects_duplicate_keys_non_canonical_json_and_jcs_sorts_utf16() {
    let text = plain_file().to_string();
    let duplicate_top = format!("{{\"label\":\"first\",{}", &text[1..]);
    assert!(matches!(
        parse_error(&duplicate_top),
        DeviceKeyError::Malformed("duplicate key")
    ));
    let protected = protected_file().to_string();
    let duplicate_nested = protected.replacen("\"m\":65536", "\"m\":65536,\"m\":65536", 1);
    assert_ne!(duplicate_nested, protected);
    assert!(matches!(
        parse_error(&duplicate_nested),
        DeviceKeyError::Malformed("duplicate key")
    ));
    for bad in [
        format!("{text} x"),
        format!("{text}{text}"),
        with_field(&plain_file(), "extra", json!(true)),
        with_field(&plain_file(), "extra", json!([1])),
        text.replace("\"version\":1", "\"version\":1.0"),
        text.replace("\"version\":1", "\"version\":01"),
        text.replace("\"version\":1", "\"version\":-0"),
        text.replace("\"version\":1", "\"version\":1e0"),
        "[1]".to_owned(),
        String::new(),
        text.replace("\"PC test\"", "\"PC\\ud800test\""),
        text.replace("\"PC test\"", "\"PC\u{1}test\""),
        "{\"a\":{\"b\":{\"c\":{\"d\":{\"e\":1}}}}}".to_owned(),
    ] {
        assert!(
            matches!(parse_error(&bad), DeviceKeyError::Malformed(_)),
            "accepted malformed JSON: {bad:?}"
        );
    }
    let spaced = format!("\n\t{} \r\n", text);
    assert!(KeyFile::parse(&spaced).is_ok());
    let escaped_label = text.replace("\"PC test\"", "\"\\u0050C test\"");
    assert_eq!(
        KeyFile::parse(&escaped_label).expect("escapes").label(),
        "PC test"
    );
    let surrogate_label = text.replace("\"PC test\"", "\"\\ud83d\\ude00\"");
    assert_eq!(
        KeyFile::parse(&surrogate_label).expect("pair").label(),
        "\u{1F600}"
    );

    let entries = vec![
        ("\u{FFFD}".to_owned(), Json::Int(5)),
        ("\u{1F600}".to_owned(), Json::Int(4)),
        ("é".to_owned(), Json::Int(3)),
        ("a".to_owned(), Json::Int(2)),
        ("B".to_owned(), Json::Int(1)),
    ];
    let expected = "{\"B\":1,\"a\":2,\"é\":3,\"\u{1F600}\":4,\"\u{FFFD}\":5}";
    assert_eq!(canonical(&Json::Object(entries.clone())), expected);
    let mut reversed = entries;
    reversed.reverse();
    assert_eq!(canonical(&Json::Object(reversed)), expected);

    let tricky = "\"\\\u{8}\u{c}\n\r\t\u{1}\u{1f}\u{7f}é\u{1F600}/";
    let escaped = r#""\"\\\b\f\n\r\t\u0001\u001f"#.to_owned() + "\u{7f}é\u{1F600}/\"";
    assert_eq!(canonical(&jstr(tricky)), escaped);
    assert_eq!(canonical(&Json::Null), "null");
    assert_eq!(canonical(&Json::Int(-5)), "-5");
    assert_eq!(canonical(&Json::Int(0)), "0");
    assert_eq!(canonical(&Json::Object(Vec::new())), "{}");

    let parsed = parse_document(r#"{"b":"é","a":{"x":-7}}"#).expect("parse");
    assert_eq!(canonical(&parsed), "{\"a\":{\"x\":-7},\"b\":\"é\"}");
}
