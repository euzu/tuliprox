use crate::{
    app::components::{ActionCard, TextButton},
    i18n::use_translation,
    services::DialogService,
    utils::{get_local_storage_item, set_local_storage_item},
};
use gloo_events::EventListener;
use std::collections::HashSet;
use yew::{platform::spawn_local, prelude::*};

/// Written by the build script, one headline per line, newest first.
const HEADLINES: &str = include_str!(concat!(env!("OUT_DIR"), "/whats_new.txt"));
const SEEN_KEY: &str = "tp-whats-new-seen";
const CARD_ENTRIES: usize = 3;

/// Every headline with a mark whether this browser has not shown it yet.
fn mark_new<'a>(headlines: &'a str, seen: &str) -> Vec<(&'a str, bool)> {
    let seen: HashSet<&str> = seen.lines().collect();
    headlines.lines().map(|headline| (headline, !seen.contains(headline))).collect()
}

fn headline_list(entries: &[(&str, bool)], new_label: &str) -> Html {
    // The changelog is written in English.
    html! {
        <ul class="tp__whats-new__list" lang="en" dir="ltr">
            { for entries.iter().map(|(headline, is_new)| html! {
                <li>
                    <span>{ (*headline).to_string() }</span>
                    if *is_new { <span class="tp__whats-new__badge">{ new_label.to_string() }</span> }
                </li>
            }) }
        </ul>
    }
}

#[component]
pub fn WhatsNewActionCard() -> Html {
    let translate = use_translation();
    let dialog = use_context::<DialogService>();
    let seen = use_state(|| get_local_storage_item(SEEN_KEY).unwrap_or_default());
    {
        // Another tab of this browser showed the headlines.
        let seen = seen.clone();
        use_effect_with((), move |()| {
            let listener = web_sys::window().map(|window| {
                EventListener::new(&window, "storage", move |_| {
                    seen.set(get_local_storage_item(SEEN_KEY).unwrap_or_default());
                })
            });
            move || drop(listener)
        });
    }
    let entries = mark_new(HEADLINES, &seen);
    let new_count = entries.iter().filter(|(_, is_new)| *is_new).count();
    let new_label = translate.t("LABEL.NEW");

    let handle_show = {
        let content = html! {
            <section class="tp__whats-new" aria-labelledby="tp-whats-new-title">
                <h2 id="tp-whats-new-title">{ translate.t("LABEL.WHATS_NEW") }</h2>
                { headline_list(&entries, &new_label) }
            </section>
        };
        let seen = seen.clone();
        Callback::from(move |_| {
            let Some(dialog) = dialog.clone() else { return };
            let content = content.clone();
            set_local_storage_item(SEEN_KEY, HEADLINES);
            seen.set(HEADLINES.to_string());
            spawn_local(async move {
                let _ = dialog.content(content, None, true).await;
            });
        })
    };

    let subtitle = if new_count == 0 {
        translate.t("LABEL.WHATS_NEW_NONE")
    } else {
        translate.t("LABEL.WHATS_NEW_COUNT").replace("{count}", &new_count.to_string())
    };

    html! {
        <ActionCard icon="Star" classname="tp__whats-new-card" title={translate.t("LABEL.WHATS_NEW")} subtitle={subtitle}>
          { headline_list(&entries[..entries.len().min(CARD_ENTRIES)], &new_label) }
          <TextButton name="whats-new" title={translate.t("LABEL.SHOW_ALL")} icon="Star" onclick={handle_show} />
        </ActionCard>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_unseen_headlines_are_new() {
        assert_eq!(mark_new("C\nB\nA", ""), [("C", true), ("B", true), ("A", true)]);
        assert_eq!(mark_new("C\nB\nA", "B\nA"), [("C", true), ("B", false), ("A", false)]);
        assert_eq!(mark_new("C\nB", "C\nB\nA"), [("C", false), ("B", false)]);
        assert_eq!(mark_new("", "A"), []);
    }

    #[test]
    fn the_build_embeds_headlines() {
        assert!(HEADLINES.lines().count() > CARD_ENTRIES);
        assert!(!HEADLINES.contains("**"));
    }
}
