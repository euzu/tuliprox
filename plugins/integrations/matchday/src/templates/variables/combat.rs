//! Combat-sport variables: fighters, card segments, bout lists and results.

use crate::templates::{
    context::{GameContext, RenderSettings, TemplateContext},
    naming,
    variables::{datetime, util},
};

/// Sports whose events are fight cards.
pub const COMBAT_SPORTS: &[&str] = &["mma", "boxing"];

const SEGMENT_DISPLAY_NAMES: &[(&str, &str)] =
    &[("early_prelims", "Early Prelims"), ("prelims", "Prelims"), ("main_card", "Main Card")];

const RESULT_DISPLAY_NAMES: &[(&str, &str)] = &[
    ("ko", "KO"),
    ("tko", "TKO"),
    ("submission", "Submission"),
    ("decision_unanimous", "Decision (Unanimous)"),
    ("decision_split", "Decision (Split)"),
    ("decision_majority", "Decision (Majority)"),
];

const RESULT_SHORT_NAMES: &[(&str, &str)] = &[
    ("ko", "KO"),
    ("tko", "TKO"),
    ("submission", "SUB"),
    ("decision_unanimous", "UD"),
    ("decision_split", "SD"),
    ("decision_majority", "MD"),
];

const WEIGHT_CLASS_ABBREV: &[(&str, &str)] = &[
    ("Strawweight", "SW"),
    ("Flyweight", "FLW"),
    ("Bantamweight", "BW"),
    ("Featherweight", "FW"),
    ("Lightweight", "LW"),
    ("Welterweight", "WW"),
    ("Middleweight", "MW"),
    ("Light Heavyweight", "LHW"),
    ("Heavyweight", "HW"),
    ("Women's Strawweight", "WSW"),
    ("Women's Flyweight", "WFLW"),
    ("Women's Bantamweight", "WBW"),
    ("Women's Featherweight", "WFW"),
];

fn combat_event(game: Option<&GameContext>) -> Option<&crate::model::Event> {
    let event = util::event(game)?;
    COMBAT_SPORTS.contains(&event.sport.as_str()).then_some(event)
}

fn result_name(table: &[(&str, &str)], method: &str) -> String {
    table.iter().find_map(|(key, name)| (*key == method).then_some(*name)).unwrap_or(method).to_string()
}

pub fn fighter1(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    combat_event(game).map(|event| event.home.name.clone()).unwrap_or_default()
}

pub fn fighter2(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    combat_event(game).map(|event| event.away.name.clone()).unwrap_or_default()
}

pub fn fighter1_last(ctx: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    naming::surnames(&fighter1(ctx, game, s))
}

pub fn fighter2_last(ctx: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    naming::surnames(&fighter2(ctx, game, s))
}

pub fn matchup_combat(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let Some(event) = combat_event(game) else {
        return String::new();
    };
    match (event.home.name.is_empty(), event.away.name.is_empty()) {
        (false, false) => format!("{} vs {}", event.home.name, event.away.name),
        (false, true) => event.home.name.clone(),
        (true, false) => event.away.name.clone(),
        _ => String::new(),
    }
}

pub fn event_number(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let Some(event) = combat_event(game) else {
        return String::new();
    };
    for text in [&event.name, &event.short_name] {
        if let Some(number) = ufc_number(text) {
            return number;
        }
    }
    String::new()
}

fn ufc_number(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let index = lower.find("ufc")?;
    let rest = text.get(index + 3..)?;
    let number: String = rest.chars().skip_while(|ch| *ch == ' ').take_while(char::is_ascii_digit).collect();
    (!number.is_empty()).then_some(number)
}

pub fn event_title(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    combat_event(game).map(|event| event.name.clone()).unwrap_or_default()
}

pub fn card_segment(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    game.and_then(|game| game.card_segment.clone()).unwrap_or_default()
}

pub fn card_segment_display(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let Some(segment) = game.and_then(|game| game.card_segment.clone()) else {
        return String::new();
    };
    SEGMENT_DISPLAY_NAMES
        .iter()
        .find_map(|(code, name)| (*code == segment).then_some(*name).map(str::to_string))
        .unwrap_or_else(|| segment.split('_').map(title_word).collect::<Vec<_>>().join(" "))
}

fn title_word(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase(),
        None => String::new(),
    }
}

fn segment_time(game: Option<&GameContext>, segment: &str, settings: &RenderSettings) -> String {
    let Some(event) = combat_event(game) else {
        return String::new();
    };
    event.segment_times.get(segment).map(|unix| datetime::format_time(*unix, settings)).unwrap_or_default()
}

pub fn main_card_time(_: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    segment_time(game, "main_card", s)
}

pub fn prelims_time(_: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    segment_time(game, "prelims", s)
}

pub fn early_prelims_time(_: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    segment_time(game, "early_prelims", s)
}

pub fn bout_count(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let Some(event) = combat_event(game) else {
        return String::new();
    };
    if event.bouts.is_empty() {
        String::new()
    } else {
        event.bouts.len().to_string()
    }
}

fn bouts_in(event: &crate::model::Event, segment: Option<&str>) -> String {
    event
        .bouts
        .iter()
        .filter(|bout| segment.is_none_or(|segment| bout.segment == segment))
        .map(|bout| format!("{} vs {}", bout.fighter1, bout.fighter2))
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn fight_card(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    combat_event(game).map(|event| bouts_in(event, None)).unwrap_or_default()
}

pub fn main_card_bouts(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    combat_event(game).map(|event| bouts_in(event, Some("main_card"))).unwrap_or_default()
}

pub fn prelims_bouts(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    combat_event(game).map(|event| bouts_in(event, Some("prelims"))).unwrap_or_default()
}

pub fn early_prelims_bouts(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    combat_event(game).map(|event| bouts_in(event, Some("early_prelims"))).unwrap_or_default()
}

fn method(game: Option<&GameContext>) -> Option<String> {
    combat_event(game).and_then(|event| event.fight_result_method.clone())
}

pub fn fight_result(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    method(game).map(|method| result_name(RESULT_DISPLAY_NAMES, &method)).unwrap_or_default()
}

pub fn fight_result_short(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    method(game).map(|method| result_name(RESULT_SHORT_NAMES, &method).to_uppercase()).unwrap_or_default()
}

pub fn finish_round(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    combat_event(game).and_then(|event| event.finish_round).map(|round| round.to_string()).unwrap_or_default()
}

pub fn finish_time(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    combat_event(game).and_then(|event| event.finish_time.clone()).unwrap_or_default()
}

pub fn finish_info(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let Some(event) = combat_event(game) else {
        return String::new();
    };
    let mut parts = Vec::new();
    if let Some(round) = event.finish_round {
        parts.push(format!("R{round}"));
    }
    if let Some(time) = event.finish_time.as_deref().filter(|time| !time.is_empty()) {
        parts.push(time.to_string());
    }
    parts.join(" ")
}

pub fn weight_class(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    combat_event(game).and_then(|event| event.weight_class.clone()).unwrap_or_default()
}

pub fn weight_class_short(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let Some(weight) = combat_event(game).and_then(|event| event.weight_class.clone()) else {
        return String::new();
    };
    WEIGHT_CLASS_ABBREV
        .iter()
        .find_map(|(name, abbrev)| (*name == weight).then_some(*abbrev).map(str::to_string))
        .unwrap_or_else(|| weight.chars().take(2).collect::<String>().to_uppercase())
}

pub fn fighter1_record(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    combat_event(game).and_then(|event| event.home.record_summary.clone()).unwrap_or_default()
}

pub fn fighter2_record(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    combat_event(game).and_then(|event| event.away.record_summary.clone()).unwrap_or_default()
}

pub fn judge_scores(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let Some(event) = combat_event(game) else {
        return String::new();
    };
    let Some(method) = event.fight_result_method.as_deref() else {
        return String::new();
    };
    if !method.contains("decision") {
        return String::new();
    }
    if event.fighter1_scores.is_empty() || event.fighter2_scores.is_empty() {
        return String::new();
    }
    if let ([first], [second]) = (event.fighter1_scores.as_slice(), event.fighter2_scores.as_slice()) {
        return format!("{first}-{second}");
    }
    event
        .fighter1_scores
        .iter()
        .zip(event.fighter2_scores.iter())
        .map(|(first, second)| format!("{first}-{second}"))
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn fight_summary(_: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    let Some(event) = combat_event(game) else {
        return String::new();
    };
    let Some(method) = event.fight_result_method.as_deref() else {
        return String::new();
    };
    let short = result_name(RESULT_SHORT_NAMES, method).to_uppercase();
    if method.contains("decision") {
        let scores = judge_scores(&TemplateContext::empty(), game, s);
        return if scores.is_empty() { short } else { format!("{short} {scores}") };
    }
    let mut parts = vec![short];
    if let Some(round) = event.finish_round {
        parts.push(format!("R{round}"));
    }
    if let Some(time) = event.finish_time.as_deref().filter(|time| !time.is_empty()) {
        parts.push(time.to_string());
    }
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::templates::testing::{bout, event, team};

    fn mma_event() -> crate::model::Event {
        let mut ev = event(
            team("1", "Alexander Volkanovski", "Volkanovski", "VOL", "ufc", "mma"),
            team("2", "Diego Lopes", "Lopes", "LOP", "ufc", "mma"),
            "ufc",
            "mma",
            1_800_000_000,
        );
        ev.name = "UFC 325: Volkanovski vs Lopes".into();
        ev.short_name = "UFC 325".into();
        ev.bouts = vec![
            bout("A Fighter", "B Fighter", "early_prelims", 0),
            bout("C Fighter", "D Fighter", "prelims", 1),
            bout("Alexander Volkanovski", "Diego Lopes", "main_card", 2),
        ];
        ev.fight_result_method = Some("tko".into());
        ev.finish_round = Some(2);
        ev.finish_time = Some("4:31".into());
        ev.weight_class = Some("Featherweight".into());
        ev.home.record_summary = Some("28-4-0".into());
        ev.away.record_summary = Some("27-8-0".into());
        ev.segment_times.insert("main_card".into(), 1_800_010_800);
        ev
    }

    #[test]
    fn fighter_identity_and_title() {
        let s = RenderSettings::default();
        let game = Some(GameContext::event(mma_event()));
        let ctx = TemplateContext::empty();
        assert_eq!(fighter1(&ctx, game.as_ref(), &s), "Alexander Volkanovski");
        assert_eq!(fighter2(&ctx, game.as_ref(), &s), "Diego Lopes");
        assert_eq!(fighter1_last(&ctx, game.as_ref(), &s), "Volkanovski");
        assert_eq!(fighter2_last(&ctx, game.as_ref(), &s), "Lopes");
        assert_eq!(matchup_combat(&ctx, game.as_ref(), &s), "Alexander Volkanovski vs Diego Lopes");
        assert_eq!(event_number(&ctx, game.as_ref(), &s), "325");
        assert_eq!(event_title(&ctx, game.as_ref(), &s), "UFC 325: Volkanovski vs Lopes");
    }

    #[test]
    fn card_segments_and_bouts() {
        let s = RenderSettings::default();
        let mut game = GameContext::event(mma_event());
        game.card_segment = Some("main_card".into());
        let game = Some(game);
        let ctx = TemplateContext::empty();
        assert_eq!(card_segment(&ctx, game.as_ref(), &s), "main_card");
        assert_eq!(card_segment_display(&ctx, game.as_ref(), &s), "Main Card");
        assert_eq!(bout_count(&ctx, game.as_ref(), &s), "3");
        assert_eq!(
            fight_card(&ctx, game.as_ref(), &s),
            "A Fighter vs B Fighter\nC Fighter vs D Fighter\nAlexander Volkanovski vs Diego Lopes"
        );
        assert_eq!(main_card_bouts(&ctx, game.as_ref(), &s), "Alexander Volkanovski vs Diego Lopes");
        assert_eq!(prelims_bouts(&ctx, game.as_ref(), &s), "C Fighter vs D Fighter");
        assert_eq!(early_prelims_bouts(&ctx, game.as_ref(), &s), "A Fighter vs B Fighter");
    }

    #[test]
    fn fight_results_and_finish_info() {
        let s = RenderSettings::default();
        let game = Some(GameContext::event(mma_event()));
        let ctx = TemplateContext::empty();
        assert_eq!(fight_result(&ctx, game.as_ref(), &s), "TKO");
        assert_eq!(fight_result_short(&ctx, game.as_ref(), &s), "TKO");
        assert_eq!(finish_round(&ctx, game.as_ref(), &s), "2");
        assert_eq!(finish_time(&ctx, game.as_ref(), &s), "4:31");
        assert_eq!(finish_info(&ctx, game.as_ref(), &s), "R2 4:31");
        assert_eq!(weight_class(&ctx, game.as_ref(), &s), "Featherweight");
        assert_eq!(weight_class_short(&ctx, game.as_ref(), &s), "FW");
        assert_eq!(fighter1_record(&ctx, game.as_ref(), &s), "28-4-0");
        assert_eq!(fighter2_record(&ctx, game.as_ref(), &s), "27-8-0");
        assert_eq!(fight_summary(&ctx, game.as_ref(), &s), "TKO R2 4:31");
    }

    #[test]
    fn decisions_show_judge_scores() {
        let s = RenderSettings::default();
        let mut ev = mma_event();
        ev.fight_result_method = Some("decision_unanimous".into());
        ev.finish_round = None;
        ev.finish_time = None;
        ev.fighter1_scores = vec![48, 49, 48];
        ev.fighter2_scores = vec![47, 46, 47];
        let game = Some(GameContext::event(ev));
        let ctx = TemplateContext::empty();
        assert_eq!(fight_result(&ctx, game.as_ref(), &s), "Decision (Unanimous)");
        assert_eq!(judge_scores(&ctx, game.as_ref(), &s), "48-47, 49-46, 48-47");
        assert_eq!(fight_summary(&ctx, game.as_ref(), &s), "UD 48-47, 49-46, 48-47");
    }

    #[test]
    fn boxing_keeps_fighter_vars_and_empties_card_data() {
        let s = RenderSettings::default();
        let ev = event(
            team("1", "Errol Spence Jr.", "Spence", "SPE", "boxing", "boxing"),
            team("2", "Tim Tszyu", "Tszyu", "TSZ", "boxing", "boxing"),
            "boxing",
            "boxing",
            1_800_000_000,
        );
        let game = Some(GameContext::event(ev));
        let ctx = TemplateContext::empty();
        assert_eq!(fighter1(&ctx, game.as_ref(), &s), "Errol Spence Jr.");
        assert_eq!(fighter2(&ctx, game.as_ref(), &s), "Tim Tszyu");
        assert_eq!(event_number(&ctx, game.as_ref(), &s), "");
        assert_eq!(fight_card(&ctx, game.as_ref(), &s), "");
        assert_eq!(bout_count(&ctx, game.as_ref(), &s), "");
        assert_eq!(weight_class(&ctx, game.as_ref(), &s), "");
        assert_eq!(fight_result(&ctx, game.as_ref(), &s), "");
        assert_eq!(judge_scores(&ctx, game.as_ref(), &s), "");
    }

    #[test]
    fn non_combat_events_are_empty() {
        let s = RenderSettings::default();
        let ev = event(
            team("1", "A", "A", "A", "nfl", "football"),
            team("2", "B", "B", "B", "nfl", "football"),
            "nfl",
            "football",
            1_800_000_000,
        );
        let game = Some(GameContext::event(ev));
        assert_eq!(fighter1(&TemplateContext::empty(), game.as_ref(), &s), "");
        assert_eq!(event_title(&TemplateContext::empty(), game.as_ref(), &s), "");
    }

    #[test]
    fn event_number_handles_case_changing_non_ascii_text() {
        let s = RenderSettings::default();
        let ctx = TemplateContext::empty();
        for (name, expected) in
            [("İUFCİ 325", ""), ("İstanbul UFC 325: Main Card", "325"), ("GROẞ UFC 325", "325"), ("ẞUFC", "")]
        {
            let mut ev = mma_event();
            ev.name = name.into();
            ev.short_name = String::new();
            let game = Some(GameContext::event(ev));
            assert_eq!(event_number(&ctx, game.as_ref(), &s), expected, "{name}");
        }
    }
}
