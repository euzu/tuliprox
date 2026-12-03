//! Broadcast variables: networks and national-TV status.

use crate::templates::{
    context::{GameContext, RenderSettings, TemplateContext},
    variables::util,
};

/// Subscription services, ordered last.
const SUBSCRIPTION_NETWORKS: &[&str] = &["NBA League Pass", "NHL.TV", "ESPN+", "Peacock", "MLB.TV", "MLS Season Pass"];

/// National broadcast networks.
const NATIONAL_NETWORKS: &[&str] = &[
    "ABC",
    "CBS",
    "NBC",
    "FOX",
    "ESPN",
    "ESPN2",
    "TNT",
    "TBS",
    "NFL Network",
    "NBA TV",
    "NHL Network",
    "MLB Network",
    "FS1",
    "FS2",
    "USA Network",
];

/// The condition's narrower national set.
pub(crate) const CONDITION_NATIONAL: &[&str] = &["abc", "cbs", "nbc", "fox", "espn", "espn2", "tnt", "tbs"];

fn names(game: Option<&GameContext>) -> Vec<String> {
    util::event(game).map(|event| event.broadcasts.iter().map(|b| b.name.clone()).collect()).unwrap_or_default()
}

fn sorted(names: &[String]) -> Vec<String> {
    let national = names.iter().filter(|name| NATIONAL_NETWORKS.contains(&name.as_str()));
    let subscription = names.iter().filter(|name| SUBSCRIPTION_NETWORKS.contains(&name.as_str()));
    let other = names
        .iter()
        .filter(|name| !NATIONAL_NETWORKS.contains(&name.as_str()) && !SUBSCRIPTION_NETWORKS.contains(&name.as_str()));
    national.chain(other).chain(subscription).cloned().collect()
}

pub fn broadcast_simple(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    sorted(&names(game)).join(", ")
}

pub fn broadcast_network(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    sorted(&names(game)).first().cloned().unwrap_or_default()
}

pub fn broadcast_national_network(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    names(game).into_iter().filter(|name| NATIONAL_NETWORKS.contains(&name.as_str())).collect::<Vec<_>>().join(", ")
}

pub fn is_national_broadcast(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let national = names(game).iter().any(|name| NATIONAL_NETWORKS.contains(&name.as_str()));
    if national {
        "true".into()
    } else {
        "false".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::Broadcast,
        templates::testing::{event, team},
    };

    #[test]
    fn broadcasts_sort_national_other_subscription() {
        let mut ev = event(
            team("1", "A", "A", "A", "nba", "basketball"),
            team("2", "B", "B", "B", "nba", "basketball"),
            "nba",
            "basketball",
            1_800_000_000,
        );
        ev.broadcasts = vec![
            Broadcast { name: "NBA League Pass".into(), market: None },
            Broadcast { name: "ABC".into(), market: None },
            Broadcast { name: "YES".into(), market: None },
        ];
        let game = Some(GameContext::event(ev));
        let s = RenderSettings::default();
        assert_eq!(broadcast_simple(&TemplateContext::empty(), game.as_ref(), &s), "ABC, YES, NBA League Pass");
        assert_eq!(broadcast_network(&TemplateContext::empty(), game.as_ref(), &s), "ABC");
        assert_eq!(broadcast_national_network(&TemplateContext::empty(), game.as_ref(), &s), "ABC");
        assert_eq!(is_national_broadcast(&TemplateContext::empty(), game.as_ref(), &s), "true");
    }

    #[test]
    fn the_national_variable_uses_the_wider_network_set() {
        let mut ev = event(
            team("1", "A", "A", "A", "nfl", "football"),
            team("2", "B", "B", "B", "nfl", "football"),
            "nfl",
            "football",
            1_800_000_000,
        );
        ev.broadcasts = vec![Broadcast { name: "NFL Network".into(), market: None }];
        let game = Some(GameContext::event(ev));
        let s = RenderSettings::default();
        assert_eq!(is_national_broadcast(&TemplateContext::empty(), game.as_ref(), &s), "true");
        assert_eq!(broadcast_national_network(&TemplateContext::empty(), game.as_ref(), &s), "NFL Network");
    }

    #[test]
    fn no_broadcasts_is_empty_and_not_national() {
        let s = RenderSettings::default();
        assert_eq!(broadcast_simple(&TemplateContext::empty(), None, &s), "");
        assert_eq!(is_national_broadcast(&TemplateContext::empty(), None, &s), "false");
    }
}
