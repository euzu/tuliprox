//! Season-type variables.

use crate::{
    model::SeasonType,
    templates::{
        context::{GameContext, RenderSettings, TemplateContext},
        variables::util,
    },
};

fn season_type(game: Option<&GameContext>) -> Option<SeasonType> {
    util::event(game).and_then(|event| event.season_type)
}

fn season_name(value: SeasonType) -> &'static str {
    match value {
        SeasonType::Preseason => "preseason",
        SeasonType::Regular => "regular",
        SeasonType::Postseason => "postseason",
        SeasonType::Offseason => "offseason",
    }
}

pub fn season_type_var(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    season_type(game).map(season_name).unwrap_or_default().to_string()
}

pub fn is_playoff(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    if season_type(game) == Some(SeasonType::Postseason) {
        "true".into()
    } else {
        String::new()
    }
}

pub fn is_preseason(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    if season_type(game) == Some(SeasonType::Preseason) {
        "true".into()
    } else {
        String::new()
    }
}

pub fn is_regular_season(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    if season_type(game) == Some(SeasonType::Regular) {
        "true".into()
    } else {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::templates::testing::{event, team};

    #[test]
    fn season_types_render() {
        let s = RenderSettings::default();
        let mut ev = event(
            team("1", "A", "A", "A", "nfl", "football"),
            team("2", "B", "B", "B", "nfl", "football"),
            "nfl",
            "football",
            1_800_000_000,
        );
        ev.season_type = Some(SeasonType::Postseason);
        let game = Some(GameContext::event(ev));
        assert_eq!(season_type_var(&TemplateContext::empty(), game.as_ref(), &s), "postseason");
        assert_eq!(is_playoff(&TemplateContext::empty(), game.as_ref(), &s), "true");
        assert_eq!(is_preseason(&TemplateContext::empty(), game.as_ref(), &s), "");
        assert_eq!(is_regular_season(&TemplateContext::empty(), game.as_ref(), &s), "");
    }
}
