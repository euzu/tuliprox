use crate::utils::{config_file_reader, open_file};
use log::{debug, warn};
use shared::{error::TuliproxError, model::TemplateDefinitionDto};
use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
};

fn read_template_definition(
    template_file: &Path,
    resolve_var: bool,
) -> Result<Option<TemplateDefinitionDto>, TuliproxError> {
    match open_file(template_file) {
        Ok(file) => {
            let maybe_definition: Result<TemplateDefinitionDto, _> =
                shared::utils::yaml_from_reader(config_file_reader(file, resolve_var));
            match maybe_definition {
                Ok(definition) => Ok(Some(definition)),
                Err(err) => Err(TuliproxError::Config(format!(
                    "Failed to parse template file {}: {err}",
                    template_file.to_string_lossy()
                ))),
            }
        }
        Err(err) => {
            if err.kind() == ErrorKind::NotFound {
                debug!("Optional template file not found: {}", template_file.to_str().unwrap_or("?"));
                Ok(None)
            } else {
                warn!("Can't read template file {}: {err}", template_file.to_str().unwrap_or("?"));
                Err(TuliproxError::Config(format!(
                    "Can't read template file {}: {err}",
                    template_file.to_string_lossy()
                )))
            }
        }
    }
}

fn merge_template_definitions(definitions: Vec<TemplateDefinitionDto>) -> Option<TemplateDefinitionDto> {
    let mut merged = Vec::new();
    for mut definition in definitions {
        merged.append(&mut definition.templates);
    }
    if merged.is_empty() {
        None
    } else {
        Some(TemplateDefinitionDto { templates: merged })
    }
}

fn read_templates_from_file(
    templates_file: &Path,
    resolve_env: bool,
) -> Result<Option<(Vec<PathBuf>, TemplateDefinitionDto)>, TuliproxError> {
    match read_template_definition(templates_file, resolve_env)? {
        Some(definition) => Ok(Some((vec![templates_file.to_path_buf()], definition))),
        None => Ok(None),
    }
}

fn read_templates_from_directory(
    path: &Path,
    resolve_env: bool,
) -> Result<Option<(Vec<PathBuf>, TemplateDefinitionDto)>, TuliproxError> {
    let files = crate::utils::collect_config_yaml_files(path)
        .map_err(|err| TuliproxError::Config(format!("Failed to read templates {err}")))?;

    let mut definitions = vec![];
    let mut loaded_template_files = vec![];
    for file_path in files {
        match read_template_definition(&file_path, resolve_env) {
            Ok(Some(definition)) => {
                loaded_template_files.push(file_path);
                definitions.push(definition);
            }
            Ok(None) => {}
            Err(err) => {
                return Err(TuliproxError::Config(format!(
                    "Failed to read template file {}: {err}",
                    file_path.display()
                )))
            }
        }
    }

    if definitions.is_empty() {
        return Ok(None);
    }

    Ok(merge_template_definitions(definitions).map(|definition| (loaded_template_files, definition)))
}

/// Parses one template file from its text, with the same `${env:VAR}`
/// resolution the file reader applies when `resolve_env` is set.
pub fn parse_templates_text(text: &str, resolve_env: bool) -> Result<TemplateDefinitionDto, TuliproxError> {
    if resolve_env {
        let resolved = crate::utils::resolve_env_var(text);
        shared::utils::yaml_from_str(&resolved).map_err(|err| TuliproxError::Config(format!("{err}")))
    } else {
        shared::utils::yaml_from_str(text).map_err(|err| TuliproxError::Config(format!("{err}")))
    }
}

pub fn read_templates_file(
    templates_file: &str,
    resolve_env: bool,
) -> Result<Option<(Vec<PathBuf>, TemplateDefinitionDto)>, TuliproxError> {
    let path = PathBuf::from(templates_file);
    match std::fs::metadata(&path) {
        Ok(metadata) => {
            if metadata.is_file() {
                read_templates_from_file(&path, resolve_env)
            } else if metadata.is_dir() {
                read_templates_from_directory(&path, resolve_env)
            } else {
                warn!("Template path exists but is neither file nor directory: {}", path.to_string_lossy());
                Ok(None)
            }
        }
        Err(err) => {
            if err.kind() == ErrorKind::NotFound {
                debug!("Optional template path not found: {}", path.to_string_lossy());
                Ok(None)
            } else {
                warn!("Can't read template path metadata for {}: {err}", path.to_string_lossy());
                Err(TuliproxError::Config(format!(
                    "Can't read template path metadata for {}: {err}",
                    path.to_string_lossy()
                )))
            }
        }
    }
}
