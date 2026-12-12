//! Unit tests for the add-on manifest format and validation.

use crate::addon::*;

const VALID: &str = r#"{
    "name": "nodejs",
    "icon": "nodejs",
    "category": "runtime",
    "version": {
        "static": {
            "versions": [
                { "version": "24.11.1", "tag": "LTS", "preferred": true },
                { "version": "26.0.0", "tag": "latest" }
            ]
        }
    },
    "scripts": {
        "debian": { "install": "apt-get install -y nodejs", "verify": "node --version" },
        "ubuntu": { "install": "apt-get install -y nodejs" }
    },
    "requires": [ { "addon": "python", "version": ">= 3.11" } ],
    "devices": [ "gpu" ]
}"#;

#[test]
fn valid_manifest_parses() {
    let m = Manifest::from_json(VALID).expect("valid manifest must parse");
    assert_eq!(m.name, "nodejs");
    assert_eq!(m.icon.as_deref(), Some("nodejs"));
    assert_eq!(m.category, "runtime");
    assert_eq!(m.scripts.len(), 2);
    assert_eq!(m.scripts["debian"].install, "apt-get install -y nodejs");
    assert_eq!(
        m.scripts["debian"].verify.as_deref(),
        Some("node --version")
    );
    assert_eq!(m.requires.len(), 1);
    assert_eq!(m.requires[0].addon, "python");
    assert_eq!(m.devices, vec!["gpu"]);
}

#[test]
fn valid_manifest_round_trips_through_json() {
    let m = Manifest::from_json(VALID).expect("parse");
    let json = serde_json::to_string(&m).expect("serialize");
    let back = Manifest::from_json(&json).expect("re-parse");
    assert_eq!(m, back);
}

#[test]
fn minimal_manifest_is_valid() {
    let m = Manifest::from_json(
        r#"{"name": "go", "category": "language", "version": { "static": { "versions": [ { "version": "1.24.0", "tag": "stable", "preferred": true } ] }}, "scripts": { "debian": { "install": "echo go" } } }"#,
    )
    .expect("parse");
    assert_eq!(m.icon, None);
    assert!(m.requires.is_empty());
    assert!(m.devices.is_empty());
    assert_eq!(
        m.version,
        VersionSource::Static {
            versions: vec![Version {
                version: "1.24.0".to_owned(),
                tag: "stable".to_owned(),
                preferred: true
            }]
        }
    );
}

#[test]
fn upstream_version_source_is_valid() {
    let m = Manifest::from_json(
        r#"{"name": "docker", "category": "tool", "version": { "upstream": { "url": "https://example.com/versions.json" }}, "scripts": { "debian": { "install": "echo docker" } } }"#,
    )
    .expect("parse");
    assert!(matches!(m.version, VersionSource::Upstream { .. }));
}

/// Every invalid case: the error must name the failing field, and no two
/// cases may produce the same error message (each field fails distinctly).
#[test]
fn every_invalid_field_errors_distinctly() {
    let base = serde_json::to_value(Manifest::from_json(VALID).expect("parse")).expect("serialize");

    struct Case<'a> {
        name: &'a str,
        apply: fn(&mut serde_json::Map<String, serde_json::Value>),
    }

    let cases: &[Case] = &[
        // name
        Case {
            name: "name missing",
            apply: |o| {
                o.remove("name");
            },
        },
        Case {
            name: "name empty",
            apply: |o| {
                o.insert("name".to_owned(), serde_json::json!(""));
            },
        },
        Case {
            name: "name uppercase",
            apply: |o| {
                o.insert("name".to_owned(), serde_json::json!("NodeJS"));
            },
        },
        Case {
            name: "name starts with dash",
            apply: |o| {
                o.insert("name".to_owned(), serde_json::json!("-go"));
            },
        },
        Case {
            name: "name too long",
            apply: |o| {
                o.insert(
                    "name".to_owned(),
                    serde_json::json!(format!("{:0>64}", "x")),
                );
            },
        },
        // icon
        Case {
            name: "icon empty",
            apply: |o| {
                o.insert("icon".to_owned(), serde_json::json!(""));
            },
        },
        Case {
            name: "icon has a dot",
            apply: |o| {
                o.insert("icon".to_owned(), serde_json::json!("node.js"));
            },
        },
        // category
        Case {
            name: "category empty",
            apply: |o| {
                o.insert("category".to_owned(), serde_json::json!(""));
            },
        },
        Case {
            name: "category uppercase",
            apply: |o| {
                o.insert("category".to_owned(), serde_json::json!("Runtime"));
            },
        },
        // version
        Case {
            name: "version static without versions",
            apply: |o| {
                o.insert(
                    "version".to_owned(),
                    serde_json::json!({ "static": { "versions": [] } }),
                );
            },
        },
        Case {
            name: "version static with two preferred",
            apply: |o| {
                o.insert("version".to_owned(), serde_json::json!({ "static": { "versions": [ { "version": "1.0.0", "tag": "a", "preferred": true }, { "version": "2.0.0", "tag": "b", "preferred": true } ] } }));
            },
        },
        Case {
            name: "version bad shape",
            apply: |o| {
                o.insert("version".to_owned(), serde_json::json!({ "static": { "versions": [ { "version": "1.2x", "tag": "stable", "preferred": true } ] } }));
            },
        },
        Case {
            name: "version empty tag",
            apply: |o| {
                o.insert("version".to_owned(), serde_json::json!({ "static": { "versions": [ { "version": "1.0.0", "tag": "", "preferred": true } ] } }));
            },
        },
        Case {
            name: "version upstream ftp url",
            apply: |o| {
                o.insert(
                    "version".to_owned(),
                    serde_json::json!({ "upstream": { "url": "ftp://example.com/versions.json" } }),
                );
            },
        },
        Case {
            name: "version upstream empty url",
            apply: |o| {
                o.insert(
                    "version".to_owned(),
                    serde_json::json!({ "upstream": { "url": "" } }),
                );
            },
        },
        // scripts
        Case {
            name: "scripts empty",
            apply: |o| {
                o.insert("scripts".to_owned(), serde_json::json!({}));
            },
        },
        Case {
            name: "script distro uppercase",
            apply: |o| {
                o.insert(
                    "scripts".to_owned(),
                    serde_json::json!({ "Debian": { "install": "apt-get install -y nodejs" } }),
                );
            },
        },
        Case {
            name: "script install empty",
            apply: |o| {
                o.get_mut("scripts")
                    .and_then(|s| s.as_object_mut())
                    .and_then(|d| d.get_mut("debian"))
                    .and_then(|d| d.as_object_mut())
                    .map(|d| d.insert("install".to_owned(), serde_json::json!("")));
            },
        },
        Case {
            name: "script verify empty",
            apply: |o| {
                o.get_mut("scripts")
                    .and_then(|s| s.as_object_mut())
                    .and_then(|d| d.get_mut("debian"))
                    .and_then(|d| d.as_object_mut())
                    .map(|d| d.insert("verify".to_owned(), serde_json::json!("")));
            },
        },
        // requires
        Case {
            name: "requires duplicate add-on",
            apply: |o| {
                o.insert(
                    "requires".to_owned(),
                    serde_json::json!([ { "addon": "python" }, { "addon": "python" } ]),
                );
            },
        },
        Case {
            name: "requires bad add-on name",
            apply: |o| {
                o.insert(
                    "requires".to_owned(),
                    serde_json::json!([ { "addon": "Python!" } ]),
                );
            },
        },
        Case {
            name: "requires empty version constraint",
            apply: |o| {
                o.insert(
                    "requires".to_owned(),
                    serde_json::json!([ { "addon": "python", "version": "" } ]),
                );
            },
        },
        // devices
        Case {
            name: "devices duplicate",
            apply: |o| {
                o.insert("devices".to_owned(), serde_json::json!(["gpu", "gpu"]));
            },
        },
        Case {
            name: "device uppercase",
            apply: |o| {
                o.insert("devices".to_owned(), serde_json::json!(["GPU"]));
            },
        },
        Case {
            name: "device empty",
            apply: |o| {
                o.insert("devices".to_owned(), serde_json::json!([""]));
            },
        },
        // structure
        Case {
            name: "unknown field",
            apply: |o| {
                o.insert("bogus".to_owned(), serde_json::json!(1));
            },
        },
        Case {
            name: "name wrong type",
            apply: |o| {
                o.insert("name".to_owned(), serde_json::json!(7));
            },
        },
        Case {
            name: "category missing",
            apply: |o| {
                o.remove("category");
            },
        },
    ];

    let mut messages = Vec::new();
    for case in cases {
        let mut mutated = base.clone();
        (case.apply)(mutated.as_object_mut().expect("root is an object"));
        let text = serde_json::to_string(&mutated).expect("serialize");
        let err = match Manifest::from_json(&text) {
            Err(err) => err,
            Ok(m) => panic!("{}: expected failure, got {m:?}", case.name),
        };
        let message = err.to_string();
        assert!(
            !messages.contains(&message),
            "{}: error not distinct: {message}",
            case.name
        );
        messages.push(message);
    }
}

/// Boundary-uppercase labels must be rejected with the field-specific
/// variant: the documented contract is lowercase-only labels
/// (`^[a-z0-9][a-z0-9-]*[a-z0-9]$`). The interior check already catches
/// "NodeJS"-style names; this guards the boundary bytes (`Go`, "Node", "GO",
/// "PythonX", "GITHUB" for `name`; "Icon" for `icon`; "Py" for
/// `requires[].addon`).
#[test]
fn boundary_uppercase_labels_are_rejected() {
    let base = serde_json::json!({
        "name": "nodejs",
        "category": "runtime",
        "version": { "static": { "versions": [ { "version": "1.0.0", "tag": "stable", "preferred": true } ] } },
        "scripts": { "debian": { "install": "echo go" } },
    });

    // name: boundary uppercase rejected with InvalidName
    for value in ["Go", "Node", "GO", "PythonX", "GITHUB"] {
        let mut m = base.clone();
        m.as_object_mut()
            .unwrap()
            .insert("name".to_owned(), serde_json::json!(value));
        let text = serde_json::to_string(&m).expect("serialize");
        let err = match Manifest::from_json(&text) {
            Err(err) => err,
            Ok(m) => panic!("name {value:?}: expected failure, got {m:?}"),
        };
        assert!(
            matches!(err, ManifestError::InvalidName(_)),
            "name {value:?}: expected InvalidName, got {err:?}"
        );
    }

    // icon: boundary uppercase rejected with InvalidIcon
    let mut m = base.clone();
    m.as_object_mut()
        .unwrap()
        .insert("icon".to_owned(), serde_json::json!("Icon"));
    let text = serde_json::to_string(&m).expect("serialize");
    let err = match Manifest::from_json(&text) {
        Err(err) => err,
        Ok(m) => panic!("icon Icon: expected failure, got {m:?}"),
    };
    assert!(
        matches!(err, ManifestError::InvalidIcon(_)),
        "icon Icon: expected InvalidIcon, got {err:?}"
    );

    // requires[].addon: boundary uppercase rejected with InvalidRequire
    let mut m = base.clone();
    m.as_object_mut().unwrap().insert(
        "requires".to_owned(),
        serde_json::json!([{ "addon": "Py" }]),
    );
    let text = serde_json::to_string(&m).expect("serialize");
    let err = match Manifest::from_json(&text) {
        Err(err) => err,
        Ok(m) => panic!("requires.addon Py: expected failure, got {m:?}"),
    };
    assert!(
        matches!(err, ManifestError::InvalidRequire { .. }),
        "requires.addon Py: expected InvalidRequire, got {err:?}"
    );
}
