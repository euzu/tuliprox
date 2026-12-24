//! `host-v1-4`: read programmes from the guide the host stored for a target.

pub use crate::bindings::tuliprox::plugin::host_v1_4::GuideProgramme;
use crate::sys;

/// The programmes of `channel_ids` that overlap `[from, to)`, from the guide the last update stored for `target`.
/// [`GuideProgramme::channel`] is the position in `channel_ids`.
///
/// Errors: `forbidden`, `invalid-args:<reason>`, `unknown-target:<name>` and `unavailable`. The host takes at most
/// 200 channel ids and 14 days per call and answers with at most 5000 programmes.
pub fn programmes<S: AsRef<str>>(
    target: &str,
    channel_ids: &[S],
    from: i64,
    to: i64,
) -> Result<Vec<GuideProgramme>, String> {
    let channel_ids: Vec<String> = channel_ids.iter().map(|id| id.as_ref().to_string()).collect();
    sys::guide_programmes(target, &channel_ids, from, to)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock;

    #[test]
    fn programmes_come_from_the_guide_of_the_target_in_channel_order() {
        mock::reset();
        mock::add_guide_programme("TV", "two", 100, 200, "Second");
        mock::add_guide_programme("TV", "one", 100, 200, "First");
        mock::add_guide_programme("TV", "one", 300, 400, "Later");
        let found = programmes("TV", &["one", "two"], 0, 300).expect("guide");
        let rows: Vec<(u32, &str)> = found.iter().map(|row| (row.channel, row.title.as_str())).collect();
        assert_eq!(rows, [(0, "First"), (1, "Second")]);
        assert_eq!(programmes("Other", &["one"], 0, 300).map(|rows| rows.len()), Err("unavailable".to_string()));
    }
}
