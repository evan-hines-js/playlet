use playlet_niro::Playlet;
use serde_json::json;
use std::{fs, num::NonZeroU32, os::unix::fs::PermissionsExt, path::Path};

pub fn worker(dir: &Path, seconds: u32) -> Playlet {
    let cli = dir.join("openshell");
    fs::write(&cli, include_bytes!("../../../../tests/fixtures/openshell")).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
    let config = serde_json::from_value(json!({
        "workers":{"test":{"labels":{},"sandbox":{
            "source":{"template":"test"}, "policy":{"version":1},
            "tasks":{"convert":{"program":"/opt/convert","output":"report"}}
        }}}, "policies":{}, "exceptions":[]
    }))
    .unwrap();
    Playlet::new(
        config,
        "test".into(),
        NonZeroU32::new(seconds).unwrap(),
        cli,
    )
    .unwrap()
}
