use yew::{component, html, Children, Html, Properties};

#[derive(Properties, PartialEq)]
pub struct PageHeaderProps {
    pub title: String,
    #[prop_or_default]
    pub subtitle: Option<String>,
    /// The actions of the page.
    #[prop_or_default]
    pub children: Children,
}

/// The head every page starts with: the title, and the actions of the page at the other end.
#[component]
pub fn PageHeader(props: &PageHeaderProps) -> Html {
    html! {
        <header class="tp__page-header">
            <div class="tp__page-header__text">
                <h1>{ &props.title }</h1>
                if let Some(subtitle) = &props.subtitle {
                    <p>{ subtitle }</p>
                }
            </div>
            if !props.children.is_empty() {
                <div class="tp__page-header__actions">{ props.children.clone() }</div>
            }
        </header>
    }
}
