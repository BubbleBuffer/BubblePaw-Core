use super::*;

const CONFIG: &str = "\
[model]
provider='demo'
main='demo/first'
[providers.demo]
kind='scripted'
models=[{id='first'}]
";

fn options(root: &Path, config: &str) -> ConfigOptions {
    std::fs::write(root.join("config.toml"), config).unwrap();
    ConfigOptions {
        workspace: Some(root.to_owned()),
        data_dir: Some(root.join("data")),
        config_file: Some(root.join("config.toml")),
        home: None,
        env: Some(Vec::new()),
        overrides: Vec::new(),
    }
}

#[test]
fn loads_on_a_first_run_without_any_provider_or_credential() {
    let root = tempfile::tempdir().unwrap();
    let config = HostConfig::load(ConfigOptions {
        workspace: Some(root.path().to_owned()),
        data_dir: Some(root.path().join("data")),
        config_file: None,
        home: Some(root.path().join("home")),
        env: Some(Vec::new()),
        overrides: Vec::new(),
    })
    .unwrap();
    assert!(!config.settings().main_model.is_empty());
    assert!(!config.data_dir().join("host.json").exists());

    let keyed = "\
[model]
provider='keyed'
main='keyed/model'
[providers.keyed]
kind='chat-completions'
base_url='http://127.0.0.1:9/v1'
key_env='KEYED_API_KEY'
models=[{id='model'}]
";
    let loaded = HostConfig::load(options(root.path(), keyed)).unwrap();
    assert_eq!(loaded.settings().main_model, "keyed/model");
}

#[test]
fn a_set_override_follows_the_data_dir_option() {
    let root = tempfile::tempdir().unwrap();
    let mut options = options(root.path(), CONFIG);
    let other = root.path().join("other");
    options.overrides = vec![Override::set(&format!("storage.data_dir={:?}", other)).unwrap()];
    let config = HostConfig::load(options).unwrap();
    assert_eq!(config.data_dir(), std::path::absolute(other).unwrap());
}

#[test]
fn an_invalid_project_file_names_its_path() {
    let root = tempfile::tempdir().unwrap();
    let mut options = options(root.path(), CONFIG);
    options.config_file = None;
    std::fs::create_dir(root.path().join(".bubblepaw")).unwrap();
    let project = root.path().join(".bubblepaw/config.toml");
    std::fs::write(&project, "[model\nkey='secret'").unwrap();
    match HostConfig::load(options) {
        Err(ConfigError::File { path, message }) => {
            assert_eq!(path, project);
            assert!(!message.contains("secret"), "{message}");
        }
        other => panic!("expected a file error, got {:?}", other.err()),
    }
}
