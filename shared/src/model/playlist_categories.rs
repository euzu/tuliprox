use crate::model::TargetBouquetMode;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default, PartialEq)]
pub struct PlaylistClusterCategoriesDto {
    #[serde(default)]
    pub live: Option<Vec<String>>,
    #[serde(default)]
    pub vod: Option<Vec<String>>,
    #[serde(default)]
    pub series: Option<Vec<String>>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default, PartialEq)]
pub struct PlaylistCategoriesDto {
    #[serde(default)]
    pub xtream: Option<PlaylistClusterCategoriesDto>,
    #[serde(default)]
    pub m3u: Option<PlaylistClusterCategoriesDto>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default, PartialEq)]
pub struct PlaylistClusterBouquetDto {
    #[serde(default)]
    pub live: Option<Vec<String>>,
    #[serde(default)]
    pub vod: Option<Vec<String>>,
    #[serde(default)]
    pub series: Option<Vec<String>>,
}

impl PlaylistClusterBouquetDto {
    /// Sorts the lists and drops repeated entries.
    pub fn sort_and_dedup(&mut self) {
        Self::canonicalize_cluster_list(&mut self.live);
        Self::canonicalize_cluster_list(&mut self.vod);
        Self::canonicalize_cluster_list(&mut self.series);
    }

    pub fn canonicalize_for_target(&mut self) {
        self.sort_and_dedup();

        // An empty cluster is meaningful when another cluster has a selection:
        // it excludes that entire cluster. Only an entirely empty target means
        // unrestricted and is normalized to a single canonical representation.
        if self.is_target_unrestricted() {
            self.live = None;
            self.vod = None;
            self.series = None;
        }
    }

    #[inline]
    pub fn is_target_unrestricted(&self) -> bool {
        self.live.as_ref().is_none_or(Vec::is_empty)
            && self.vod.as_ref().is_none_or(Vec::is_empty)
            && self.series.as_ref().is_none_or(Vec::is_empty)
    }

    fn canonicalize_cluster_list(list: &mut Option<Vec<String>>) {
        if let Some(items) = list {
            items.sort_unstable();
            items.dedup();
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default, PartialEq)]
pub struct PlaylistBouquetDto {
    #[serde(default)]
    pub xtream: Option<PlaylistClusterBouquetDto>,
    #[serde(default)]
    pub m3u: Option<PlaylistClusterBouquetDto>,
    /// Whitelist shows only the listed groups; blacklist hides them and shows every other group.
    #[serde(default)]
    pub xtream_mode: TargetBouquetMode,
    #[serde(default)]
    pub m3u_mode: TargetBouquetMode,
    /// Per-user order of the Xtream categories. On save, `None` keeps the stored order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xtream_order: Option<PlaylistClusterCategoryOrderDto>,
    /// Per-user order of the M3U categories. On save, `None` keeps the stored order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub m3u_order: Option<PlaylistClusterCategoryOrderDto>,
}

/// Per-user order of the categories of one cluster. Without an order the provider
/// order applies.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(tag = "mode", content = "names", rename_all = "snake_case")]
pub enum UserCategoryOrder {
    /// A-Z by name, ignoring case; later categories are sorted in.
    Asc,
    /// Z-A by name, ignoring case; later categories are sorted in.
    Desc,
    /// The listed names first, in this order; unlisted categories follow in provider order.
    Custom(Vec<String>),
}

impl UserCategoryOrder {
    /// Sorts `items` in this order. The sort is stable, so items with the same key keep the
    /// provider order.
    pub fn sort_by_name<T>(&self, items: &mut [T], name: impl Fn(&T) -> &str) {
        match self {
            Self::Asc => items.sort_by_cached_key(|item| name(item).to_lowercase()),
            Self::Desc => items.sort_by_cached_key(|item| std::cmp::Reverse(name(item).to_lowercase())),
            Self::Custom(names) => {
                let mut positions = std::collections::HashMap::with_capacity(names.len());
                for (index, listed) in names.iter().enumerate() {
                    positions.entry(listed.as_str()).or_insert(index);
                }
                items.sort_by_cached_key(|item| positions.get(name(item)).copied().unwrap_or(usize::MAX));
            }
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default, PartialEq, Eq)]
pub struct PlaylistClusterCategoryOrderDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live: Option<UserCategoryOrder>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vod: Option<UserCategoryOrder>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series: Option<UserCategoryOrder>,
}

impl PlaylistClusterCategoryOrderDto {
    pub fn is_empty(&self) -> bool { self.live.is_none() && self.vod.is_none() && self.series.is_none() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sorted(order: &UserCategoryOrder, items: &[&str]) -> Vec<String> {
        let mut items: Vec<String> = items.iter().map(ToString::to_string).collect();
        order.sort_by_name(&mut items, String::as_str);
        items
    }

    #[test]
    fn sort_by_name_orders_by_mode() {
        let items = ["news", "Sports", "Kids", "adult"];
        assert_eq!(sorted(&UserCategoryOrder::Asc, &items), ["adult", "Kids", "news", "Sports"]);
        assert_eq!(sorted(&UserCategoryOrder::Desc, &items), ["Sports", "news", "Kids", "adult"]);
    }

    #[test]
    fn custom_order_puts_listed_names_first_and_keeps_provider_order_for_the_rest() {
        let order = UserCategoryOrder::Custom(vec![
            "Sports".to_string(),
            "Gone".to_string(),
            "news".to_string(),
            "Sports".to_string(),
        ]);
        assert_eq!(sorted(&order, &["New B", "news", "New A", "Sports"]), ["Sports", "news", "New B", "New A"]);
    }

    #[test]
    fn bouquet_orders_round_trip_and_old_clients_omit_m3u_order() {
        let bouquet = PlaylistBouquetDto {
            xtream_order: Some(PlaylistClusterCategoryOrderDto {
                live: Some(UserCategoryOrder::Asc),
                ..Default::default()
            }),
            m3u_order: Some(PlaylistClusterCategoryOrderDto {
                live: Some(UserCategoryOrder::Desc),
                ..Default::default()
            }),
            ..Default::default()
        };
        let json = serde_json::to_string(&bouquet).expect("serialize");
        assert!(json.contains(r#""xtream_order":{"live":{"mode":"asc"}}"#), "{json}");
        assert!(json.contains(r#""m3u_order":{"live":{"mode":"desc"}}"#), "{json}");
        assert_eq!(serde_json::from_str::<PlaylistBouquetDto>(&json).expect("parse"), bouquet);

        // A payload from an older client has no m3u_order and parses to None,
        // which keeps the stored M3U order on save.
        let old = serde_json::from_str::<PlaylistBouquetDto>(r#"{"xtream_order":{"live":{"mode":"asc"}}}"#)
            .expect("parse old client payload");
        assert_eq!(old.m3u_order, None);
        assert_eq!(
            old.xtream_order,
            Some(PlaylistClusterCategoryOrderDto { live: Some(UserCategoryOrder::Asc), ..Default::default() })
        );
    }

    #[test]
    fn order_serializes_with_a_mode_tag() {
        let order = PlaylistClusterCategoryOrderDto {
            live: Some(UserCategoryOrder::Asc),
            vod: Some(UserCategoryOrder::Custom(vec!["A".to_string()])),
            series: None,
        };
        let json = serde_json::to_string(&order).expect("serialize");
        assert_eq!(json, r#"{"live":{"mode":"asc"},"vod":{"mode":"custom","names":["A"]}}"#);
        assert_eq!(serde_json::from_str::<PlaylistClusterCategoryOrderDto>(&json).expect("parse"), order);
    }
}
