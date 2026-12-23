use serde::{Deserialize, Serialize};

/// One file as served by the mapping-file and template-file API.
///
/// `text` is the file content exactly as written on disk. `${env:VAR}`
/// references in it are never resolved. `hash` is the lowercase hex blake3
/// digest of the raw file bytes and is sent back on save to detect changes.
/// A file that is not valid UTF-8 is listed with `unreadable: true`, empty
/// text and no names; its hash still covers the raw bytes.
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
pub struct ConfigFileDto {
    pub name: String,
    pub text: String,
    pub hash: String,
    /// The mapping ids (`mapping_ids`) or template names (`template_names`) the file defines.
    #[serde(alias = "mapping_ids", alias = "template_names")]
    pub names: Vec<String>,
    #[serde(default)]
    pub unreadable: bool,
}

/// Save body for one mapping file: the new raw text plus the hash the client
/// read. The text is written byte for byte as sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigFileSaveDto {
    pub text: String,
    pub hash: String,
}

/// Check body for one mapping file. Validation runs on the complete mapping
/// set with `text` in place of the named file, without writing anything.
/// When `hash` is given it must match the file on disk, as on save.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigFileCheckDto {
    pub name: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
}

/// Answer to a successful save: the file name and its new hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigFileSavedDto {
    pub name: String,
    pub hash: String,
}

/// Answer to a successful check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigFileCheckResultDto {
    pub valid: bool,
}

/// Error answer of the mapping-file API.
///
/// `line` and `column` are 1-based when known. For YAML errors they point
/// into the file text; for mapper script errors (`in_script`) they point into
/// the script text. `hash` carries the current hash of the file on a conflict answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ConfigFileErrorDto {
    pub error: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<usize>,
    #[serde(default)]
    pub in_script: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
}
