//! A JSON form for operating-system strings that crosses the terminal
//! protocol between two processes of one build on one machine. Text that is
//! valid UTF-8 stays a JSON string; anything else is its raw bytes, so a
//! path or argument that is not UTF-8 arrives byte for byte instead of being
//! replaced or refused (serde's own `PathBuf` form refuses it).

use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Encoded {
    Text(String),
    Bytes(Vec<u8>),
}

fn encode(value: &OsStr) -> Encoded {
    match value.to_str() {
        Some(text) => Encoded::Text(text.to_owned()),
        None => Encoded::Bytes(bytes(value)),
    }
}

fn decode(value: Encoded) -> OsString {
    match value {
        Encoded::Text(text) => text.into(),
        Encoded::Bytes(bytes) => from_bytes(bytes),
    }
}

#[cfg(unix)]
fn bytes(value: &OsStr) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    value.as_bytes().to_vec()
}

#[cfg(unix)]
fn from_bytes(bytes: Vec<u8>) -> OsString {
    use std::os::unix::ffi::OsStringExt;
    OsString::from_vec(bytes)
}

#[cfg(not(unix))]
fn bytes(value: &OsStr) -> Vec<u8> {
    value.to_string_lossy().into_owned().into_bytes()
}

#[cfg(not(unix))]
fn from_bytes(bytes: Vec<u8>) -> OsString {
    String::from_utf8_lossy(&bytes).into_owned().into()
}

pub(crate) fn serialize<S: Serializer>(value: &OsString, serializer: S) -> Result<S::Ok, S::Error> {
    encode(value).serialize(serializer)
}

pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<OsString, D::Error> {
    Encoded::deserialize(deserializer).map(decode)
}

pub(crate) mod list {
    use super::*;

    pub(crate) fn serialize<S: Serializer>(
        values: &[OsString],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(values.iter().map(|value| encode(value)))
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<OsString>, D::Error> {
        Ok(Vec::<Encoded>::deserialize(deserializer)?
            .into_iter()
            .map(decode)
            .collect())
    }
}

pub(crate) mod path {
    use super::*;

    pub(crate) fn serialize<S: Serializer>(
        value: &std::path::Path,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        encode(value.as_os_str()).serialize(serializer)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<PathBuf, D::Error> {
        Encoded::deserialize(deserializer).map(|value| decode(value).into())
    }
}

pub(crate) mod env {
    use super::*;

    pub(crate) fn serialize<S: Serializer>(
        values: &[(OsString, Option<OsString>)],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(
            values
                .iter()
                .map(|(name, value)| (encode(name), value.as_deref().map(encode))),
        )
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<(OsString, Option<OsString>)>, D::Error> {
        Ok(
            Vec::<(Encoded, Option<Encoded>)>::deserialize(deserializer)?
                .into_iter()
                .map(|(name, value)| (decode(name), value.map(decode)))
                .collect(),
        )
    }
}
