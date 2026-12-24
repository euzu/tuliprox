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

/// One operation in a batch config file change request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ConfigFileChangeDto {
    Create { name: String, text: String },
    Save { name: String, text: String, hash: String },
    Rename { name: String, to: String, hash: String },
    Delete { name: String, hash: String },
}

/// Batch change body for mapping or template files.
/// With `dry_run` set, all checks run without modifying disk or reloading.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigFileChangesDto {
    pub changes: Vec<ConfigFileChangeDto>,
    #[serde(default)]
    pub dry_run: bool,
}

/// Answer to a successful check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigFileCheckResultDto {
    pub valid: bool,
}

/// Body of a mapping test run: the edited text of one mapping file, the
/// mapping and the input to preview it on, an optional case-insensitive
/// search text matched against channel name and group, and the number of
/// matched channels to collect. The text replaces its file only for this
/// request and is never written. `limit` defaults to 20 and the server
/// clamps it to 1..=100.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MappingTestRequestDto {
    pub name: String,
    pub text: String,
    pub mapping_id: String,
    pub input_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

/// One field whose value differs after the test mapping ran. For the `url`
/// field the values stay empty, so only the change itself is reported and
/// no stream address reaches the answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MappingTestChangedFieldDto {
    pub field: String,
    pub old_value: String,
    pub new_value: String,
}

/// One channel the test mapping adds, by the name and group it receives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MappingTestAddedChannelDto {
    pub name: String,
    pub group: String,
}

/// The preview of one stored channel the test mapping matched. `name` and
/// `group` hold the values before the mapping ran. A channel whose rules
/// matched without changing a field appears with empty `changed_fields`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MappingTestChannelDto {
    pub name: String,
    pub group: String,
    pub changed_fields: Vec<MappingTestChangedFieldDto>,
    pub added_channels: Vec<MappingTestAddedChannelDto>,
    pub matched_rules: usize,
    pub diagnostics: Vec<String>,
}

/// Answer to a mapping test run. `inspected` counts the stored channels
/// the run looked at; `stopped_early` is set when the run ended at the
/// result limit, the inspection cap, or the time budget instead of at the
/// end of the stored playlist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MappingTestResultDto {
    pub inspected: usize,
    pub stopped_early: bool,
    pub channels: Vec<MappingTestChannelDto>,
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
