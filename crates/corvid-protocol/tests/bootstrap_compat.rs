use std::path::Path;

use prost_types::DescriptorProto;
use prost_types::field_descriptor_proto::{Label, Type};

const PACKAGE: &str = "corvid.protocol.v1";

struct ExpectedField {
    name: &'static str,
    number: i32,
    wire_type: Type,
    label: Label,
    type_name: Option<&'static str>,
}

fn find_message<'a>(messages: &'a [DescriptorProto], name: &str) -> &'a DescriptorProto {
    messages
        .iter()
        .find(|message| message.name() == name)
        .unwrap_or_else(|| panic!("missing permanent bootstrap message {name}"))
}

fn assert_fields(messages: &[DescriptorProto], message_name: &str, expected: &[ExpectedField]) {
    let message = find_message(messages, message_name);
    for spec in expected {
        let field = message
            .field
            .iter()
            .find(|field| field.number() == spec.number)
            .unwrap_or_else(|| {
                panic!(
                    "permanent bootstrap field {message_name}.{} (#{}) was removed or renumbered",
                    spec.name, spec.number
                )
            });
        assert_eq!(
            field.name(),
            spec.name,
            "permanent bootstrap field {message_name}#{} changed name",
            spec.number
        );
        assert_eq!(
            field.r#type(),
            spec.wire_type,
            "permanent bootstrap field {message_name}.{} (#{}) changed wire type",
            spec.name,
            spec.number
        );
        assert_eq!(
            field.label(),
            spec.label,
            "permanent bootstrap field {message_name}.{} (#{}) changed label",
            spec.name,
            spec.number
        );
        if let Some(expected_type) = spec.type_name {
            assert_eq!(
                field.type_name(),
                expected_type,
                "permanent bootstrap field {message_name}.{} (#{}) changed message type",
                spec.name,
                spec.number
            );
        }
    }
}

#[test]
fn bootstrap_and_upgrade_wire_contract_remains_immutable() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let proto_path = manifest_dir.join("proto/corvid.proto");
    let include_dir = manifest_dir.join("proto");
    let descriptors = protox::compile([proto_path], [include_dir]).expect("compile corvid.proto");
    let file = descriptors
        .file
        .iter()
        .find(|file| file.package() == PACKAGE)
        .expect("missing corvid.protocol.v1 package");
    let messages = &file.message_type;

    assert_fields(
        messages,
        "Envelope",
        &[
            ExpectedField {
                name: "protocol_major",
                number: 1,
                wire_type: Type::Uint32,
                label: Label::Optional,
                type_name: None,
            },
            ExpectedField {
                name: "protocol_minor",
                number: 2,
                wire_type: Type::Uint32,
                label: Label::Optional,
                type_name: None,
            },
            ExpectedField {
                name: "request_id",
                number: 3,
                wire_type: Type::String,
                label: Label::Optional,
                type_name: None,
            },
            ExpectedField {
                name: "host_id",
                number: 4,
                wire_type: Type::String,
                label: Label::Optional,
                type_name: None,
            },
            ExpectedField {
                name: "server_epoch",
                number: 5,
                wire_type: Type::String,
                label: Label::Optional,
                type_name: None,
            },
            ExpectedField {
                name: "hello",
                number: 10,
                wire_type: Type::Message,
                label: Label::Optional,
                type_name: Some(".corvid.protocol.v1.Hello"),
            },
            ExpectedField {
                name: "hello_result",
                number: 11,
                wire_type: Type::Message,
                label: Label::Optional,
                type_name: Some(".corvid.protocol.v1.HelloResult"),
            },
            ExpectedField {
                name: "upgrade_daemon",
                number: 80,
                wire_type: Type::Message,
                label: Label::Optional,
                type_name: Some(".corvid.protocol.v1.UpgradeDaemon"),
            },
            ExpectedField {
                name: "daemon_upgrade_ready",
                number: 81,
                wire_type: Type::Message,
                label: Label::Optional,
                type_name: Some(".corvid.protocol.v1.DaemonUpgradeReady"),
            },
            ExpectedField {
                name: "error",
                number: 90,
                wire_type: Type::Message,
                label: Label::Optional,
                type_name: Some(".corvid.protocol.v1.RpcError"),
            },
        ],
    );

    assert_fields(
        messages,
        "Hello",
        &[
            ExpectedField {
                name: "controller_id",
                number: 1,
                wire_type: Type::String,
                label: Label::Optional,
                type_name: None,
            },
            ExpectedField {
                name: "supported_major_versions",
                number: 2,
                wire_type: Type::Uint32,
                label: Label::Repeated,
                type_name: None,
            },
            ExpectedField {
                name: "required_capabilities",
                number: 3,
                wire_type: Type::String,
                label: Label::Repeated,
                type_name: None,
            },
            ExpectedField {
                name: "client_version",
                number: 4,
                wire_type: Type::String,
                label: Label::Optional,
                type_name: None,
            },
        ],
    );

    assert_fields(
        messages,
        "HelloResult",
        &[
            ExpectedField {
                name: "capabilities",
                number: 1,
                wire_type: Type::String,
                label: Label::Repeated,
                type_name: None,
            },
            ExpectedField {
                name: "limits",
                number: 2,
                wire_type: Type::Message,
                label: Label::Optional,
                type_name: Some(".corvid.protocol.v1.Limits"),
            },
            ExpectedField {
                name: "writer_policy",
                number: 3,
                wire_type: Type::String,
                label: Label::Optional,
                type_name: None,
            },
            ExpectedField {
                name: "daemon_version",
                number: 5,
                wire_type: Type::String,
                label: Label::Optional,
                type_name: None,
            },
            ExpectedField {
                name: "min_compatible_client_version",
                number: 6,
                wire_type: Type::String,
                label: Label::Optional,
                type_name: None,
            },
        ],
    );

    assert_fields(
        messages,
        "Limits",
        &[
            ExpectedField {
                name: "control_frame_bytes",
                number: 1,
                wire_type: Type::Uint32,
                label: Label::Optional,
                type_name: None,
            },
            ExpectedField {
                name: "command_timeout_ms",
                number: 2,
                wire_type: Type::Uint32,
                label: Label::Optional,
                type_name: None,
            },
        ],
    );

    assert_fields(
        messages,
        "RpcError",
        &[
            ExpectedField {
                name: "code",
                number: 1,
                wire_type: Type::String,
                label: Label::Optional,
                type_name: None,
            },
            ExpectedField {
                name: "message",
                number: 2,
                wire_type: Type::String,
                label: Label::Optional,
                type_name: None,
            },
            ExpectedField {
                name: "retryable",
                number: 3,
                wire_type: Type::Bool,
                label: Label::Optional,
                type_name: None,
            },
            ExpectedField {
                name: "supported_major_versions",
                number: 4,
                wire_type: Type::Uint32,
                label: Label::Repeated,
                type_name: None,
            },
            ExpectedField {
                name: "daemon_version",
                number: 5,
                wire_type: Type::String,
                label: Label::Optional,
                type_name: None,
            },
            ExpectedField {
                name: "min_compatible_client_version",
                number: 6,
                wire_type: Type::String,
                label: Label::Optional,
                type_name: None,
            },
        ],
    );

    assert_fields(
        messages,
        "UpgradeDaemon",
        &[ExpectedField {
            name: "preserve_terminals",
            number: 1,
            wire_type: Type::Bool,
            label: Label::Optional,
            type_name: None,
        }],
    );

    assert_fields(
        messages,
        "DaemonUpgradeReady",
        &[ExpectedField {
            name: "state_directory",
            number: 1,
            wire_type: Type::Bytes,
            label: Label::Optional,
            type_name: None,
        }],
    );
}
