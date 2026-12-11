use crate::{
    app::components::{CsvTable, NoContent},
    hooks::use_service_context,
};
use shared::model::ConfigInputDto;
use std::rc::Rc;
use yew::{platform::spawn_local, prelude::*};

/// Prepares raw batch CSV text for the table view: the quoted-fields marker line is skipped and
/// rows are split quote-aware when the marker is present, then re-joined as plain rows whose
/// fields the table parser reads back without showing quote characters.
fn batch_csv_display_content(content: &str) -> String {
    let quoted = content.lines().any(shared::utils::has_quoted_fields_marker);
    let mut display = String::with_capacity(content.len());
    for line in content.lines() {
        if shared::utils::has_quoted_fields_marker(line) {
            continue;
        }
        for (index, field) in shared::utils::split_csv_line(line, ';', quoted).iter().enumerate() {
            if index > 0 {
                display.push(';');
            }
            push_display_field(&mut display, field);
        }
        display.push('\n');
    }
    display
}

/// Appends one display field, quoting it when it contains the separator or a quote so the
/// table parser returns the same field text.
fn push_display_field(content: &mut String, field: &str) {
    if field.contains(';') || field.contains('"') {
        content.push('"');
        for ch in field.chars() {
            if ch == '"' {
                content.push('"');
            }
            content.push(ch);
        }
        content.push('"');
    } else {
        content.push_str(field);
    }
}

const ACCOUNTS_TABLE_NAMESPACE: &str = "playlist.accounts_csv";
const ACCOUNTS_SCHEMA_VERSION: &str = "accounts-v1";

#[derive(Properties, Clone, PartialEq, Debug)]
pub struct BatchInputContentViewProps {
    pub input: Rc<ConfigInputDto>,
}

#[component]
pub fn BatchInputContentView(props: &BatchInputContentViewProps) -> Html {
    let services = use_service_context();

    let batch_content = use_state(|| Option::<String>::None);

    {
        let batch_content = batch_content.clone();
        let services_clone = services.clone();
        let input_clone = props.input.clone();
        use_effect_with((services.clone(), props.input.clone()), move |_| {
            let batch_content = batch_content.clone();
            let services = services_clone.clone();
            let input = input_clone.clone();
            spawn_local(async move {
                let content = services.config.get_batch_input_content(&input).await;
                batch_content.set(content);
            });
        });
    }

    let display_content =
        use_memo(batch_content.clone(), |content| content.as_ref().map(|csv| batch_csv_display_content(csv)));

    html! {
        <div class="tp__batch-input-content">
        {
            if let Some(csv) = (*display_content).as_ref() {
                html! { <CsvTable content={csv.clone()} separator={';'} first_row_is_header={true}
                    table_namespace={ACCOUNTS_TABLE_NAMESPACE} schema_version={ACCOUNTS_SCHEMA_VERSION} /> }
            } else {
                html! { <NoContent /> }
            }
        }
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::batch_csv_display_content;

    #[test]
    fn quoted_fields_marker_is_skipped_and_quotes_are_unescaped() {
        let content = "#name;username;password;url\n#!quoted-fields\nacct;user;\"p;w\"\"d\";http://p.example:8080\n";
        assert_eq!(
            batch_csv_display_content(content),
            "#name;username;password;url\nacct;user;\"p;w\"\"d\";http://p.example:8080\n"
        );

        // Without the marker, quotes stay literal field characters.
        let legacy = "#name;username;password;url\nacct;user;\"abc\";http://p.example:8080\n";
        assert_eq!(
            batch_csv_display_content(legacy),
            "#name;username;password;url\nacct;user;\"\"\"abc\"\"\";http://p.example:8080\n"
        );
    }
}
