//! Venue variables: stadium name, city, state.

use crate::templates::{
    context::{GameContext, RenderSettings, TemplateContext},
    variables::util,
};

pub fn venue(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    util::event(game).and_then(|event| event.venue.as_ref()).map(|v| v.name.clone()).unwrap_or_default()
}

pub fn venue_city(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    util::event(game).and_then(|event| event.venue.as_ref()).and_then(|v| v.city.clone()).unwrap_or_default()
}

pub fn venue_state(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    util::event(game).and_then(|event| event.venue.as_ref()).and_then(|v| v.state.clone()).unwrap_or_default()
}

pub fn venue_full(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let Some(venue) = util::event(game).and_then(|event| event.venue.as_ref()) else {
        return String::new();
    };
    [Some(venue.name.as_str()), venue.city.as_deref(), venue.state.as_deref()]
        .into_iter()
        .flatten()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::templates::testing::{event, team, with_venue};

    #[test]
    fn venue_fields_resolve() {
        let mut ev = event(
            team("1", "Detroit Lions", "Lions", "DET", "nfl", "football"),
            team("2", "Chicago Bears", "Bears", "CHI", "nfl", "football"),
            "nfl",
            "football",
            1_800_000_000,
        );
        with_venue(&mut ev, "Ford Field", "Detroit", "Michigan");
        let game = Some(GameContext::event(ev));
        let s = RenderSettings::default();
        assert_eq!(venue(&TemplateContext::empty(), game.as_ref(), &s), "Ford Field");
        assert_eq!(venue_city(&TemplateContext::empty(), game.as_ref(), &s), "Detroit");
        assert_eq!(venue_state(&TemplateContext::empty(), game.as_ref(), &s), "Michigan");
        assert_eq!(venue_full(&TemplateContext::empty(), game.as_ref(), &s), "Ford Field, Detroit, Michigan");
    }

    #[test]
    fn no_venue_is_empty() {
        let s = RenderSettings::default();
        assert_eq!(venue(&TemplateContext::empty(), None, &s), "");
        assert_eq!(venue_full(&TemplateContext::empty(), None, &s), "");
    }
}
