use crate::{
    app::{
        components::{use_plugin_ui, ActionCard, TextButton},
        context::ConfigContext,
    },
    hooks::use_service_context,
    i18n::use_translation,
    services::DialogService,
};
use shared::utils::concat_path_leading_slash;
use yew::{platform::spawn_local, prelude::*};

const TMDB_API_NOTICE: &str = "This product uses the TMDB API but is not endorsed or certified by TMDB.";
const ERSATZTV_URL: &str = "https://ersatztv.org";
const ERSATZTV_SOURCE_URL: &str = "https://github.com/ErsatzTV/ErsatzTV";
const MATCHDAY_PLUGIN_ID: &str = "matchday";
const MATCHDAY_SOURCE_URL: &str = "https://github.com/euzu/tuliprox/tree/develop/plugins/integrations/matchday";
const TEAMARR_URL: &str = "https://github.com/Pharaoh-Labs/teamarr";

/// The translated texts of the Matchday credit, shown only while the plugin is installed.
#[derive(Clone)]
struct MatchdayCredit {
    notice: String,
    source: String,
}

fn asset_url(web_path: Option<&str>, asset: &str) -> String {
    web_path.map_or_else(|| asset.to_string(), |path| concat_path_leading_slash(path, asset))
}

fn credits_content(
    title: String,
    app_logo: String,
    tmdb_logo: String,
    ersatztv_logo: String,
    ersatztv_notice: String,
    matchday: Option<MatchdayCredit>,
    lookups: &[String],
) -> Html {
    html! {
        <section class="tp__credits" aria-labelledby="tp-credits-title">
            <img class="tp__credits__app-logo" src={app_logo} alt="Tuliprox" />
            <h2 id="tp-credits-title">{title}</h2>
            <a href="https://www.themoviedb.org" target="_blank" rel="noopener noreferrer">
                <img class="tp__credits__tmdb-logo" src={tmdb_logo} alt="The Movie Database (TMDB)" />
            </a>
            <p lang="en" dir="ltr">{TMDB_API_NOTICE}</p>
            <div class="tp__credits__ersatztv">
                <a href={ERSATZTV_URL} target="_blank" rel="noopener noreferrer">
                    <img class="tp__credits__ersatztv-logo" src={ersatztv_logo} alt="ErsatzTV" />
                </a>
                <p>
                    {ersatztv_notice}
                    {" "}
                    <a href={ERSATZTV_SOURCE_URL} target="_blank" rel="noopener noreferrer">{"ErsatzTV"}</a>
                </p>
            </div>
            { for lookups.iter().map(|notice| html! { <p class="tp__credits__lookup">{ notice }</p> }) }
            if let Some(matchday) = matchday {
                <p class="tp__credits__plugin">
                    {matchday.notice}
                    {" "}
                    <a href={TEAMARR_URL} target="_blank" rel="noopener noreferrer">{"Teamarr"}</a>
                    {" · "}
                    <a href={MATCHDAY_SOURCE_URL} target="_blank" rel="noopener noreferrer">{matchday.source}</a>
                </p>
            }
        </section>
    }
}

#[component]
pub fn CreditsActionCard() -> Html {
    let translate = use_translation();
    let services = use_service_context();
    let dialog = use_context::<DialogService>();
    let plugin_ui = use_plugin_ui();
    let config_ctx = use_context::<ConfigContext>();
    let (deezer_enabled, musicbrainz_enabled) = config_ctx
        .as_ref()
        .and_then(|ctx| ctx.config.as_ref())
        .and_then(|app| app.config.metadata_update.as_ref())
        .map_or((false, false), |update| (update.deezer.enabled, update.musicbrainz.enabled));

    let web_path = services.config.ui_config.web_path.as_deref();
    let app_logo = asset_url(web_path, "/assets/tuliprox-logo.svg");
    let tmdb_logo = asset_url(web_path, "/assets/tmdb-logo.svg");
    let ersatztv_logo = asset_url(web_path, "/assets/ersatztv-logo.svg");
    let handle_credits = {
        let app_logo = app_logo.clone();
        let tmdb_logo = tmdb_logo.clone();
        let ersatztv_logo = ersatztv_logo.clone();
        let title = translate.t("LABEL.CREDITS");
        let ersatztv_notice = translate.t("LABEL.CREDITS_ERSATZTV");
        let lookup_credits: Vec<String> =
            [(deezer_enabled, "LABEL.CREDITS_DEEZER"), (musicbrainz_enabled, "LABEL.CREDITS_MUSICBRAINZ")]
                .into_iter()
                .filter(|(enabled, _)| *enabled)
                .map(|(_, key)| translate.t(key))
                .collect();
        let matchday_credit = MatchdayCredit {
            notice: translate.t("LABEL.CREDITS_MATCHDAY"),
            source: translate.t("LABEL.CREDITS_MATCHDAY_SOURCE"),
        };
        let dialog = dialog.clone();
        let plugin_ui = plugin_ui.clone();
        Callback::from(move |_| {
            if let Some(dialog) = dialog.as_ref() {
                // Read the plugin list on click, so an install after the first render is included.
                let matchday =
                    plugin_ui.as_ref().and_then(|ui| ui.plugin(MATCHDAY_PLUGIN_ID)).map(|_| matchday_credit.clone());
                let content = credits_content(
                    title.clone(),
                    app_logo.clone(),
                    tmdb_logo.clone(),
                    ersatztv_logo.clone(),
                    ersatztv_notice.clone(),
                    matchday,
                    &lookup_credits,
                );
                let dialog = dialog.clone();
                spawn_local(async move {
                    let _ = dialog.content(content, None, true).await;
                });
            }
        })
    };

    html! {
        <ActionCard
            icon="Credits"
            classname="tp__credits"
            title={translate.t("LABEL.CREDITS")}
            subtitle={translate.t("LABEL.CREDITS_CONTENT")}
        >
          <TextButton name="credits" title={translate.t("LABEL.CREDITS")} icon="Credits" onclick={handle_credits} />
        </ActionCard>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credits_assets_respect_the_configured_web_path() {
        assert_eq!(asset_url(None, "/assets/tmdb-logo.svg"), "/assets/tmdb-logo.svg");
        assert_eq!(asset_url(Some("/gateway"), "/assets/tmdb-logo.svg"), "/gateway/assets/tmdb-logo.svg");
        assert_eq!(asset_url(Some("/gateway"), "/assets/tuliprox-logo.svg"), "/gateway/assets/tuliprox-logo.svg");
        assert_eq!(asset_url(Some("/gateway"), "/assets/ersatztv-logo.svg"), "/gateway/assets/ersatztv-logo.svg");
    }

    #[test]
    fn credits_content_includes_official_logo_link_and_exact_notice() {
        let content = credits_content(
            "Credits".into(),
            "/assets/tuliprox-logo.svg".into(),
            "/assets/tmdb-logo.svg".into(),
            "/assets/ersatztv-logo.svg".into(),
            "24/7 TV channel scheduling and streaming are based on ErsatzTV (zlib license).".into(),
            None,
            &[],
        );
        let tree = format!("{content:?}");
        assert!(!tree.contains(TEAMARR_URL), "matchday credit shown without the plugin");
        assert!(!tree.contains("VesperTV"));
        for required in [
            TMDB_API_NOTICE,
            "/assets/tmdb-logo.svg",
            "/assets/tuliprox-logo.svg",
            "/assets/ersatztv-logo.svg",
            "https://www.themoviedb.org",
            ERSATZTV_URL,
            ERSATZTV_SOURCE_URL,
            "24/7 TV channel scheduling and streaming are based on ErsatzTV (zlib license).",
            "tp-credits-title",
            "tp__credits",
            "tp__credits__app-logo",
            "tp__credits__tmdb-logo",
            "tp__credits__ersatztv-logo",
        ] {
            assert!(tree.contains(required), "missing credit content: {required}");
        }
    }

    #[test]
    fn credits_content_includes_deezer_notice_when_enabled() {
        let content = credits_content(
            "Credits".into(),
            "/assets/tuliprox-logo.svg".into(),
            "/assets/tmdb-logo.svg".into(),
            "/assets/ersatztv-logo.svg".into(),
            "ErsatzTV notice".into(),
            None,
            &["Artwork lookup: Deezer".into()],
        );
        let tree = format!("{content:?}");
        assert!(tree.contains("Artwork lookup: Deezer"), "missing Deezer credit notice");
        assert!(tree.contains("tp__credits__lookup"), "missing Deezer credit class");
    }

    #[test]
    fn credits_content_includes_matchday_credit_when_installed() {
        let credit = MatchdayCredit { notice: "Matchday notice".into(), source: "Matchday source".into() };
        let content = credits_content(
            "Credits".into(),
            "/assets/tuliprox-logo.svg".into(),
            "/assets/tmdb-logo.svg".into(),
            "/assets/ersatztv-logo.svg".into(),
            "ErsatzTV notice".into(),
            Some(credit),
            &[],
        );
        let tree = format!("{content:?}");
        for required in [TMDB_API_NOTICE, "Matchday notice", "Matchday source", TEAMARR_URL, MATCHDAY_SOURCE_URL] {
            assert!(tree.contains(required), "missing credit content: {required}");
        }
    }
}
