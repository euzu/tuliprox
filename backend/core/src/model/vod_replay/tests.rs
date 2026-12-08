use super::*;
use shared::model::{EpgEpisodeNum, VodMovieIds};
use NoReplay::{Ambiguous, Unavailable};

fn film(start: i64, stop: i64, tmdb: u32, vid: u32) -> EpgProgramme {
    let mut row = EpgProgramme::new(start, stop, "festival".into());
    row.episode_nums
        .push(EpgEpisodeNum { system: Some("themoviedb.org".into()), value: format!("movie/{tmdb}").into() });
    row.vod_movie_ids = Some(VodMovieIds::One(VirtualId::new(vid)));
    row
}

fn first(movie: &MovieLink) -> Option<VirtualId> { movie.editions.as_slice().first().copied() }

#[test]
fn window_includes_both_stop_boundaries_but_not_running_or_invalid_siblings() {
    let now = 90_000;
    let oldest = now - 86_400;
    let rows = [
        film(0, oldest - 1, 42, 17),
        film(0, oldest, 42, 17),
        film(now - 8, now, 42, 17),
        film(now - 8, now + 1, 42, 17),
        film(now, now, 42, 17),
        film(now + 1, now, 42, 17),
    ];
    let schedule = ReplaySchedule::new(&rows);
    let marked = schedule.candidates(1, now).advertised(first);
    assert_eq!(rows.each_ref().map(|r| marked.contains(r)), [false, true, true, false, false, false]);
    for start in [0, now - 8] {
        assert_eq!(schedule.select(ReplayStart::Second(start), 1, now).unwrap().decide(first), Ok(VirtualId::new(17)));
    }
    assert!(schedule.candidates(0, now).advertised(first).is_empty());
}

#[test]
fn both_queries_decide_on_the_visible_edition_then_check_its_own_coverage() {
    let rows = [film(10, 20, 42, 17), film(10, 25, 42, 17), film(10, 40, 71, 8)];
    let schedule = ReplaySchedule::new(&rows);
    let candidates = schedule.candidates(1, 100);
    let point = |at, visible: fn(&MovieLink) -> Option<VirtualId>| {
        schedule.select(ReplayStart::Second(at), 1, 100).and_then(|slot| slot.decide(visible))
    };
    assert!(!candidates.has_playable(first));
    assert_eq!(point(10, first), Err(Ambiguous));
    assert_eq!(point(25, first), Err(Ambiguous));
    let feature = |link: &MovieLink| first(link).filter(|_| link.tmdb == 42);
    let marked = candidates.advertised(feature);
    assert_eq!(rows.each_ref().map(|r| marked.contains(r)), [true, true, false]);
    assert_eq!(point(10, feature), Ok(VirtualId::new(17)));
    assert_eq!(point(24, feature), Ok(VirtualId::new(17)));
    assert_eq!(point(25, feature), Err(Unavailable));
    assert_eq!(point(40, feature), Err(Unavailable));
    assert_eq!(point(10, |_| None), Err(Unavailable));
}

#[test]
fn distinct_published_links_can_resolve_to_the_same_concrete_edition() {
    let a = film(10, 20, 42, 17);
    let mut b = film(10, 30, 42, 8);
    b.vod_movie_ids.as_mut().unwrap().add_edition(VirtualId::new(17));
    let rows = [a, b];
    let schedule = ReplaySchedule::new(&rows);
    let candidates = schedule.candidates(1, 100);
    let slot = schedule.select(ReplayStart::Second(10), 1, 100).unwrap();
    let current = |movie: &MovieLink| movie.editions.as_slice().last().copied();
    assert_eq!(slot.decide(current), Ok(VirtualId::new(17)));
    let marked = candidates.advertised(current);
    assert!(rows.iter().all(|row| marked.contains(row)));
    // The presence of 17 in a sibling's list is not proof its preferred edition is visible.
    let hide_second = |movie: &MovieLink| first(movie).filter(|vid| vid.get() == 17);
    let marked = candidates.advertised(hide_second);
    assert_eq!(rows.each_ref().map(|r| marked.contains(r)), [true, false]);
    assert_eq!(slot.decide(first), Err(Ambiguous));
}

#[test]
fn minute_precision_considers_all_starts_and_an_unlinked_key_never_substitutes_an_older_film() {
    let rows = [film(0, 180, 42, 17), film(65, 75, 71, 8), EpgProgramme::new(80, 95, "festival".into())];
    let schedule = ReplaySchedule::new(&rows);
    let query = |start| schedule.select(start, 1, 200).and_then(|slot| slot.decide(first));
    assert_eq!(query(ReplayStart::Minute(60)), Err(Ambiguous));
    assert_eq!(query(ReplayStart::Second(65)), Ok(VirtualId::new(8)));
    assert_eq!(query(ReplayStart::Second(80)), Err(Unavailable));
    assert_eq!(query(ReplayStart::Second(94)), Err(Unavailable));
    assert_eq!(query(ReplayStart::Minute(120)), Ok(VirtualId::new(17)));
    assert_eq!(query(ReplayStart::Second(180)), Err(Unavailable));
    assert_eq!(
        ReplaySchedule::new(&rows[..2]).select(ReplayStart::Minute(60), 1, 200).unwrap().decide(first),
        Ok(VirtualId::new(8))
    );
}

#[test]
fn non_adjacent_airings_with_the_same_start_still_share_a_replay_key() {
    let rows = [film(10, 15, 42, 17), film(20, 25, 71, 8), film(10, 18, 83, 91)];
    let schedule = ReplaySchedule::new(&rows);
    let marked = schedule.candidates(1, 100).advertised(first);
    assert_eq!(rows.each_ref().map(|r| marked.contains(r)), [false, true, false]);
    assert_eq!(schedule.select(ReplayStart::Second(10), 1, 100).unwrap().decide(first), Err(Ambiguous));
}
