use std::{fmt, str::FromStr};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeTypeIdError;

impl fmt::Display for NodeTypeIdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("expected a lowercase, hyphenated UUID")
    }
}

impl std::error::Error for NodeTypeIdError {}

macro_rules! persistent_id {
    ($id:ident) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $id(Uuid);

        impl $id {
            pub const fn from_u128(value: u128) -> Self {
                Self(Uuid::from_u128(value))
            }
        }

        impl fmt::Display for $id {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.hyphenated().fmt(f)
            }
        }

        impl FromStr for $id {
            type Err = NodeTypeIdError;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                let parsed = Uuid::parse_str(value).map_err(|_| NodeTypeIdError)?;
                if parsed.hyphenated().to_string() != value {
                    return Err(NodeTypeIdError);
                }
                Ok(Self(parsed))
            }
        }

        impl Serialize for $id {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_str(self)
            }
        }

        impl<'de> Deserialize<'de> for $id {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let value = String::deserialize(deserializer)?;
                value.parse().map_err(serde::de::Error::custom)
            }
        }
    };
}
persistent_id!(NodeTypeId);
persistent_id!(NodeInstanceId);
persistent_id!(DelayLineId);

macro_rules! generated_id {
    ($id:ident) => {
        impl $id {
            pub fn new() -> Self {
                Self(Uuid::new_v4())
            }
        }
        impl Default for $id {
            fn default() -> Self {
                Self::new()
            }
        }
    };
}
generated_id!(NodeInstanceId);
generated_id!(DelayLineId);

/// The envelope stays independent of the settings owned by one node kind.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeData {
    pub type_uuid: NodeTypeId,
    pub data_version: u32,
    pub data: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeTypeMetadata {
    pub type_uuid: NodeTypeId,
    pub name: &'static str,
    pub data_version: u32,
    pub creatable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeDataError {
    UnknownType(NodeTypeId),
    ProductOwned(NodeTypeId),
    UnsupportedVersion {
        type_uuid: NodeTypeId,
        found: u32,
        current: u32,
    },
    MissingMigration {
        type_uuid: NodeTypeId,
        from_version: u32,
    },
    InvalidData {
        type_uuid: NodeTypeId,
        message: String,
    },
}

impl fmt::Display for NodeDataError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownType(id) => write!(f, "unknown node type {id}"),
            Self::ProductOwned(id) => write!(f, "node type {id} requires the product codec"),
            Self::UnsupportedVersion {
                type_uuid,
                found,
                current,
            } => {
                write!(
                    f,
                    "node {type_uuid} has unsupported data version {found}; current is {current}"
                )
            }
            Self::MissingMigration {
                type_uuid,
                from_version,
            } => {
                write!(
                    f,
                    "node {type_uuid} has no migration from data version {from_version}"
                )
            }
            Self::InvalidData { type_uuid, message } => write!(f, "node {type_uuid}: {message}"),
        }
    }
}

impl std::error::Error for NodeDataError {}

/// Each function validates its input contract and produces exactly its successor.
#[derive(Clone, Copy)]
pub struct NodeMigration {
    pub from_version: u32,
    pub migrate: fn(Value) -> Result<Value, String>,
}

pub fn migrate_node_data(
    saved: NodeData,
    current: u32,
    migrations: &[NodeMigration],
) -> Result<Value, NodeDataError> {
    let NodeData {
        type_uuid,
        mut data_version,
        mut data,
    } = saved;
    if data_version == 0 || current == 0 || data_version > current {
        return Err(NodeDataError::UnsupportedVersion {
            type_uuid,
            found: data_version,
            current,
        });
    }
    let invalid = |message| NodeDataError::InvalidData { type_uuid, message };
    if !data.is_object() {
        return Err(invalid("payload must be an object".into()));
    }
    while data_version < current {
        let mut candidates = migrations
            .iter()
            .filter(|step| step.from_version == data_version);
        let step = candidates.next().ok_or(NodeDataError::MissingMigration {
            type_uuid,
            from_version: data_version,
        })?;
        if candidates.next().is_some() {
            return Err(invalid(format!(
                "more than one migration from data version {data_version}"
            )));
        }
        data = (step.migrate)(data).map_err(|message| {
            invalid(format!(
                "migration {data_version} -> {} failed: {message}",
                data_version + 1
            ))
        })?;
        if !data.is_object() {
            return Err(invalid(format!(
                "migration from data version {data_version} did not produce an object"
            )));
        }
        data_version += 1;
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A type has one wire spelling, independent of UUID parser aliases.
    #[test]
    fn node_ids_accept_only_the_canonical_spelling() {
        let id = crate::Constant::TYPE_ID;
        let text = id.to_string();
        assert_eq!(text.parse::<NodeTypeId>().unwrap(), id);
        assert_eq!(
            serde_json::from_value::<NodeTypeId>(serde_json::json!(text)).unwrap(),
            id
        );
        for invalid in [
            text.to_uppercase(),
            text.replace('-', ""),
            format!("{{{text}}}"),
            "not a UUID".into(),
        ] {
            assert!(invalid.parse::<NodeTypeId>().is_err(), "{invalid}");
        }
    }

    /// Missing and additional envelope fields cannot disappear into a successful read.
    #[test]
    fn node_envelopes_are_explicit() {
        let value = serde_json::json!({
            "type_uuid": crate::Constant::TYPE_ID,
            "data_version": 1,
            "data": {"value": 0.5}
        });
        let decoded: NodeData = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), value);
        for key in ["type_uuid", "data_version", "data"] {
            let mut missing = value.clone();
            missing.as_object_mut().unwrap().remove(key);
            assert!(serde_json::from_value::<NodeData>(missing).is_err());
        }
        let mut future = value;
        future["future"] = true.into();
        assert!(serde_json::from_value::<NodeData>(future).is_err());
    }
}
