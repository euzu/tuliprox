use crate::{
    app::components::TextButton,
    hooks::use_service_context,
    i18n::{use_translation, YewI18n},
    services::{FavouriteWriteError, ToastrService, WebFavouritesService},
};
use shared::model::{PlayerFavouriteKind, PlayerFavouritesPageDto};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    rc::Rc,
};
use yew::{platform::spawn_local, prelude::*};

pub const MAX_FAVOURITES: usize = 1000;

/// Identifies one title or channel across the three favourite kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FavouriteKey {
    pub kind: PlayerFavouriteKind,
    pub virtual_id: u32,
}

impl FavouriteKey {
    pub const fn new(kind: PlayerFavouriteKind, virtual_id: u32) -> Self { Self { kind, virtual_id } }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingToggle {
    in_flight: bool,
    queued: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FinishOutcome {
    NextRequest(bool),
    Settled { displayed_changed: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ErrorOutcome {
    pub displayed_changed: bool,
    pub show_toast: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PageApplyOutcome {
    pub changed_keys: Vec<FavouriteKey>,
    pub next_offset: Option<usize>,
}

/// Pure serialized toggle machine over one key type: optimistic clicks, one request at a
/// time per key, the last wish wins, a refusal returns to the confirmed state.
/// The title favourites and the favourite teams both run on it.
#[derive(Debug, Clone)]
pub(crate) struct ToggleModel<K> {
    confirmed: HashSet<K>,
    displayed: HashSet<K>,
    pending: HashMap<K, PendingToggle>,
    initial_load_active: bool,
    touched_during_load: HashSet<K>,
    // Keys a completed write settled during the load: newer than the arriving list.
    confirmed_during_load: HashSet<K>,
}

impl<K: Clone + Eq + std::hash::Hash> PartialEq for ToggleModel<K> {
    fn eq(&self, other: &Self) -> bool {
        self.confirmed == other.confirmed
            && self.displayed == other.displayed
            && self.pending == other.pending
            && self.initial_load_active == other.initial_load_active
            && self.touched_during_load == other.touched_during_load
            && self.confirmed_during_load == other.confirmed_during_load
    }
}

impl<K: Clone + Eq + std::hash::Hash> Eq for ToggleModel<K> {}

impl<K: Clone + Eq + std::hash::Hash> Default for ToggleModel<K> {
    fn default() -> Self { Self::new() }
}

impl<K: Clone + Eq + std::hash::Hash> ToggleModel<K> {
    pub fn new() -> Self {
        Self {
            confirmed: HashSet::new(),
            displayed: HashSet::new(),
            pending: HashMap::new(),
            initial_load_active: true,
            touched_during_load: HashSet::new(),
            confirmed_during_load: HashSet::new(),
        }
    }

    pub fn is_favourite(&self, key: &K) -> bool { self.displayed.contains(key) }

    pub const fn initial_load_active(&self) -> bool { self.initial_load_active }

    pub fn displayed_keys(&self) -> impl Iterator<Item = &K> { self.displayed.iter() }

    /// Applies an optimistic click and returns `Some(target)` when a new HTTP request must start.
    pub fn toggle(&mut self, key: &K) -> Option<bool> {
        let next = !self.displayed.contains(key);
        if next {
            self.displayed.insert(key.clone());
        } else {
            self.displayed.remove(key);
        }
        if self.initial_load_active() {
            self.touched_during_load.insert(key.clone());
        }
        if let Some(entry) = self.pending.get_mut(key) {
            entry.queued = Some(next);
            return None;
        }
        self.pending.insert(key.clone(), PendingToggle { in_flight: next, queued: None });
        Some(next)
    }

    /// Finalizes a succeeded request and returns the newest differing wish, if any.
    pub fn finish_success(&mut self, key: &K, target: bool) -> FinishOutcome {
        if self.initial_load_active {
            self.confirmed_during_load.insert(key.clone());
        }
        if target {
            self.confirmed.insert(key.clone());
        } else {
            self.confirmed.remove(key);
        }
        let next_wish = self.pending.get_mut(key).and_then(|entry| entry.queued.take());
        if let Some(wish) = next_wish.filter(|&wish| wish != target) {
            if let Some(entry) = self.pending.get_mut(key) {
                entry.in_flight = wish;
            }
            return FinishOutcome::NextRequest(wish);
        }
        self.pending.remove(key);
        let prev_displayed = self.displayed.contains(key);
        if target {
            self.displayed.insert(key.clone());
        } else {
            self.displayed.remove(key);
        }
        FinishOutcome::Settled { displayed_changed: prev_displayed != target }
    }

    /// Reverts optimistic state when the server refuses a request.
    pub fn finish_error(&mut self, key: &K) -> ErrorOutcome {
        let entry = self.pending.remove(key);
        let queued = entry.and_then(|item| item.queued);
        // The list still being loaded decides again.
        self.touched_during_load.remove(key);
        let server_state = self.confirmed.contains(key);
        let prev_displayed = self.displayed.contains(key);
        if server_state {
            self.displayed.insert(key.clone());
        } else {
            self.displayed.remove(key);
        }
        ErrorOutcome { displayed_changed: prev_displayed != server_state, show_toast: queued != Some(server_state) }
    }

    /// Merges keys of the initial load that the user did not touch meanwhile. Returns the keys
    /// whose displayed state changed, so subscribers can redraw.
    pub fn apply_server_keys(&mut self, keys: impl IntoIterator<Item = K>) -> Vec<K> {
        let mut changed_keys = Vec::new();
        for key in keys {
            if self.touched_during_load.contains(&key) {
                // A click still waiting for its answer keeps the loaded state as the
                // baseline its refusal rolls back to; the display stays optimistic.
                // A write already completed during the load is newer than this list
                // and keeps its confirmed state as the baseline.
                if self.pending.contains_key(&key) && !self.confirmed_during_load.contains(&key) {
                    self.confirmed.insert(key);
                }
                continue;
            }
            self.confirmed.insert(key.clone());
            if self.displayed.insert(key.clone()) {
                changed_keys.push(key);
            }
        }
        changed_keys
    }

    pub fn finish_initial_load(&mut self) {
        self.initial_load_active = false;
        self.touched_during_load.clear();
        self.confirmed_during_load.clear();
    }
}

/// Title favourites on the shared toggle machine, with their paged initial load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FavouritesModel {
    toggle: ToggleModel<FavouriteKey>,
    initial_loaded_count: usize,
}

impl Default for FavouritesModel {
    fn default() -> Self { Self::new() }
}

impl FavouritesModel {
    pub fn new() -> Self { Self { toggle: ToggleModel::new(), initial_loaded_count: 0 } }

    pub fn is_favourite(&self, key: FavouriteKey) -> bool { self.toggle.is_favourite(&key) }

    #[cfg(test)]
    pub const fn initial_load_active(&self) -> bool { self.toggle.initial_load_active() }

    pub fn live_count(&self) -> usize {
        self.toggle.displayed_keys().filter(|key| key.kind == PlayerFavouriteKind::Live).count()
    }

    /// Applies an optimistic click and returns `Some(target)` when a new HTTP request must start.
    pub fn toggle(&mut self, key: FavouriteKey) -> Option<bool> { self.toggle.toggle(&key) }

    /// Finalizes a succeeded request and returns the newest differing wish, if any.
    pub fn finish_success(&mut self, key: FavouriteKey, target: bool) -> FinishOutcome {
        self.toggle.finish_success(&key, target)
    }

    /// Reverts optimistic state when the server refuses a request.
    pub fn finish_error(&mut self, key: FavouriteKey) -> ErrorOutcome { self.toggle.finish_error(&key) }

    /// Merges one page of the initial mount load, bounded by [`MAX_FAVOURITES`].
    pub fn apply_initial_page(&mut self, prev_offset: usize, page: &PlayerFavouritesPageDto) -> PageApplyOutcome {
        let remaining = MAX_FAVOURITES.saturating_sub(self.initial_loaded_count);
        let taken = page.items.len().min(remaining);
        self.initial_loaded_count += taken;
        let keys = page.items.iter().take(taken).map(|item| FavouriteKey::new(item.kind, item.virtual_id));
        let changed_keys = self.toggle.apply_server_keys(keys);
        let next_offset = if self.initial_loaded_count >= MAX_FAVOURITES || page.items.is_empty() {
            None
        } else {
            page.next_offset.filter(|&next| next > prev_offset)
        };
        if next_offset.is_none() {
            self.finish_initial_load();
        }
        PageApplyOutcome { changed_keys, next_offset }
    }

    pub fn finish_initial_load(&mut self) { self.toggle.finish_initial_load() }
}

#[derive(Clone, Copy)]
enum SubTarget {
    Key(FavouriteKey),
    LiveCount,
}

#[derive(Default)]
struct FavouritesInner {
    model: FavouritesModel,
    next_sub_id: u64,
    key_subs: HashMap<FavouriteKey, Vec<(u64, Callback<bool>)>>,
    live_count_subs: Vec<(u64, Callback<usize>)>,
    sub_index: HashMap<u64, SubTarget>,
}

impl FavouritesInner {
    fn alloc_id(&mut self) -> u64 {
        self.next_sub_id = self.next_sub_id.wrapping_add(1).max(1);
        self.next_sub_id
    }

    fn key_callbacks(&self, key: FavouriteKey) -> Vec<(Callback<bool>, bool)> {
        let value = self.model.is_favourite(key);
        self.key_subs.get(&key).into_iter().flatten().map(|(_, cb)| (cb.clone(), value)).collect()
    }

    fn live_count_callbacks(&self) -> (Vec<Callback<usize>>, usize) {
        let count = self.model.live_count();
        let cbs = self.live_count_subs.iter().map(|(_, cb)| cb.clone()).collect();
        (cbs, count)
    }
}

struct PendingNotifications {
    key_cbs: Vec<(Callback<bool>, bool)>,
    live_cbs: Option<(Vec<Callback<usize>>, usize)>,
}

impl PendingNotifications {
    fn emit(self) {
        for (cb, value) in self.key_cbs {
            cb.emit(value);
        }
        if let Some((cbs, count)) = self.live_cbs {
            for cb in cbs {
                cb.emit(count);
            }
        }
    }
}

struct FavouritesController {
    service: Rc<WebFavouritesService>,
    toastr: Rc<ToastrService>,
    translate: RefCell<YewI18n>,
    alive: Cell<bool>,
    inner: RefCell<FavouritesInner>,
}

impl FavouritesController {
    fn new(service: Rc<WebFavouritesService>, toastr: Rc<ToastrService>, translate: YewI18n) -> Self {
        Self {
            service,
            toastr,
            translate: RefCell::new(translate),
            alive: Cell::new(true),
            inner: RefCell::new(FavouritesInner::default()),
        }
    }

    fn set_translation(&self, translate: YewI18n) { *self.translate.borrow_mut() = translate; }

    fn dispose(&self) { self.alive.set(false); }

    fn is_favourite(&self, kind: PlayerFavouriteKind, virtual_id: u32) -> bool {
        self.inner.borrow().model.is_favourite(FavouriteKey::new(kind, virtual_id))
    }

    fn live_count(&self) -> usize { self.inner.borrow().model.live_count() }

    fn subscribe_key(&self, key: FavouriteKey, cb: Callback<bool>) -> u64 {
        let mut inner = self.inner.borrow_mut();
        let id = inner.alloc_id();
        inner.key_subs.entry(key).or_default().push((id, cb));
        inner.sub_index.insert(id, SubTarget::Key(key));
        id
    }

    fn subscribe_live_count(&self, cb: Callback<usize>) -> u64 {
        let mut inner = self.inner.borrow_mut();
        let id = inner.alloc_id();
        inner.live_count_subs.push((id, cb));
        inner.sub_index.insert(id, SubTarget::LiveCount);
        id
    }

    fn unsubscribe(&self, id: u64) {
        let mut inner = self.inner.borrow_mut();
        let Some(target) = inner.sub_index.remove(&id) else {
            return;
        };
        match target {
            SubTarget::Key(key) => {
                let empty = if let Some(list) = inner.key_subs.get_mut(&key) {
                    list.retain(|(sub_id, _)| *sub_id != id);
                    list.is_empty()
                } else {
                    false
                };
                if empty {
                    inner.key_subs.remove(&key);
                }
            }
            SubTarget::LiveCount => inner.live_count_subs.retain(|(sub_id, _)| *sub_id != id),
        }
    }

    fn start_initial_load(self: &Rc<Self>) {
        let controller = Rc::clone(self);
        spawn_local(async move {
            let mut offset = Some(0usize);
            while let Some(current_offset) = offset {
                if !controller.alive.get() {
                    return;
                }
                let Ok(Some(page)) = controller.service.list(None, current_offset).await else {
                    controller.inner.borrow_mut().model.finish_initial_load();
                    return;
                };
                if !controller.alive.get() {
                    return;
                }
                let (notifications, next_offset) = {
                    let mut inner = controller.inner.borrow_mut();
                    let prev_live = inner.model.live_count();
                    let outcome = inner.model.apply_initial_page(current_offset, &page);
                    let mut key_cbs = Vec::new();
                    for key in outcome.changed_keys {
                        key_cbs.extend(inner.key_callbacks(key));
                    }
                    let live_cbs = (inner.model.live_count() != prev_live).then(|| inner.live_count_callbacks());
                    (PendingNotifications { key_cbs, live_cbs }, outcome.next_offset)
                };
                notifications.emit();
                offset = next_offset;
            }
        });
    }

    fn toggle(self: &Rc<Self>, kind: PlayerFavouriteKind, virtual_id: u32) {
        let key = FavouriteKey::new(kind, virtual_id);
        let (start_target, notifications) = {
            let mut inner = self.inner.borrow_mut();
            let prev_live = inner.model.live_count();
            let start_target = inner.model.toggle(key);
            let key_cbs = inner.key_callbacks(key);
            let live_cbs = (inner.model.live_count() != prev_live).then(|| inner.live_count_callbacks());
            (start_target, PendingNotifications { key_cbs, live_cbs })
        };
        notifications.emit();
        if let Some(target) = start_target {
            Rc::clone(self).run_request(key, target);
        }
    }

    fn run_request(self: Rc<Self>, key: FavouriteKey, initial_target: bool) {
        spawn_local(async move {
            let mut target = initial_target;
            loop {
                let result = if target {
                    self.service.add(key.kind, key.virtual_id).await
                } else {
                    self.service.remove(key.kind, key.virtual_id).await
                };
                if !self.alive.get() {
                    return;
                }
                match result {
                    Ok(()) => {
                        let (next, notifications) = self.apply_success(key, target);
                        notifications.emit();
                        match next {
                            Some(wish) => target = wish,
                            None => return,
                        }
                    }
                    Err(err) => {
                        let (show_toast, notifications) = self.apply_error(key);
                        notifications.emit();
                        if show_toast {
                            self.show_write_error(err);
                        }
                        return;
                    }
                }
            }
        });
    }

    fn apply_success(&self, key: FavouriteKey, target: bool) -> (Option<bool>, PendingNotifications) {
        let mut inner = self.inner.borrow_mut();
        let prev_live = inner.model.live_count();
        match inner.model.finish_success(key, target) {
            FinishOutcome::NextRequest(wish) => {
                (Some(wish), PendingNotifications { key_cbs: Vec::new(), live_cbs: None })
            }
            FinishOutcome::Settled { displayed_changed } => {
                let key_cbs = if displayed_changed { inner.key_callbacks(key) } else { Vec::new() };
                let live_cbs = (inner.model.live_count() != prev_live).then(|| inner.live_count_callbacks());
                (None, PendingNotifications { key_cbs, live_cbs })
            }
        }
    }

    fn apply_error(&self, key: FavouriteKey) -> (bool, PendingNotifications) {
        let mut inner = self.inner.borrow_mut();
        let prev_live = inner.model.live_count();
        let outcome = inner.model.finish_error(key);
        let key_cbs = if outcome.displayed_changed { inner.key_callbacks(key) } else { Vec::new() };
        let live_cbs = (inner.model.live_count() != prev_live).then(|| inner.live_count_callbacks());
        (outcome.show_toast, PendingNotifications { key_cbs, live_cbs })
    }

    fn show_write_error(&self, err: FavouriteWriteError) {
        let key = match err {
            FavouriteWriteError::TooManyFavourites => "MESSAGES.WEB_PLAYER.TOO_MANY_FAVOURITES",
            FavouriteWriteError::Failed => "MESSAGES.WEB_PLAYER.FAVOURITE_UPDATE_FAILED",
        };
        let message = self.translate.borrow().t(key);
        self.toastr.error(message);
    }
}

/// Context handle shared by [`WebFavourites`] without forcing unrelated consumers to re-render.
#[derive(Clone)]
pub struct WebFavouritesContext {
    controller: Rc<FavouritesController>,
}

impl PartialEq for WebFavouritesContext {
    fn eq(&self, other: &Self) -> bool { Rc::ptr_eq(&self.controller, &other.controller) }
}

impl WebFavouritesContext {
    pub fn is_favourite(&self, kind: PlayerFavouriteKind, virtual_id: u32) -> bool {
        self.controller.is_favourite(kind, virtual_id)
    }

    pub fn live_count(&self) -> usize { self.controller.live_count() }

    pub fn toggle(&self, kind: PlayerFavouriteKind, virtual_id: u32) { self.controller.toggle(kind, virtual_id); }

    fn subscribe_key(&self, key: FavouriteKey, cb: Callback<bool>) -> u64 { self.controller.subscribe_key(key, cb) }

    fn subscribe_live_count(&self, cb: Callback<usize>) -> u64 { self.controller.subscribe_live_count(cb) }

    fn unsubscribe(&self, id: u64) { self.controller.unsubscribe(id); }
}

#[derive(Properties, Clone, PartialEq)]
pub struct WebFavouritesProps {
    #[prop_or_default]
    pub children: Children,
}

/// Holds the caller's web player favourites per kind and loads them once page by page on mount.
#[component]
pub fn WebFavourites(props: &WebFavouritesProps) -> Html {
    let services = use_service_context();
    let translate = use_translation();
    let controller = use_memo((), |()| {
        FavouritesController::new(Rc::new(WebFavouritesService::new()), Rc::clone(&services.toastr), translate.clone())
    });
    controller.set_translation(translate);

    {
        let controller = Rc::clone(&controller);
        use_effect_with((), move |()| {
            controller.start_initial_load();
            move || controller.dispose()
        });
    }

    let context = WebFavouritesContext { controller };
    html! {
        <ContextProvider<WebFavouritesContext> {context}>
            { props.children.clone() }
        </ContextProvider<WebFavouritesContext>>
    }
}

/// Subscribes only to the number of live favourites so `WebPlayerLive` ignores movie and series changes.
#[hook]
pub fn use_live_favourites_count() -> usize {
    let ctx = use_context::<WebFavouritesContext>();
    let count = ctx.as_ref().map_or(0, WebFavouritesContext::live_count);
    let rev = use_state(|| 0_u64);
    let next_rev = use_mut_ref(|| 0_u64);

    {
        let ctx = ctx.clone();
        let setter = rev.setter();
        let next_rev = Rc::clone(&next_rev);
        use_effect_with(ctx, move |ctx| {
            let sub_id = ctx.as_ref().map(|ctx| {
                if ctx.live_count() != count {
                    let val = {
                        let mut guard = next_rev.borrow_mut();
                        *guard = guard.wrapping_add(1);
                        *guard
                    };
                    setter.set(val);
                }
                let setter = setter.clone();
                let next_rev = Rc::clone(&next_rev);
                ctx.subscribe_live_count(Callback::from(move |_| {
                    let val = {
                        let mut guard = next_rev.borrow_mut();
                        *guard = guard.wrapping_add(1);
                        *guard
                    };
                    setter.set(val);
                }))
            });
            let cleanup_ctx = ctx.clone();
            move || {
                if let (Some(ctx), Some(id)) = (cleanup_ctx.as_ref(), sub_id) {
                    ctx.unsubscribe(id);
                }
            }
        });
    }

    count
}

#[derive(Properties, Clone, PartialEq, Eq)]
pub struct FavouriteButtonProps {
    pub kind: PlayerFavouriteKind,
    pub virtual_id: u32,
    #[prop_or_default]
    pub class: String,
}

/// Toggle button for one favourite item; renders again only when its own title changes.
#[component]
pub fn FavouriteButton(props: &FavouriteButtonProps) -> Html {
    let ctx = use_context::<WebFavouritesContext>();
    let translate = use_translation();
    let rev = use_state(|| 0_u64);
    let next_rev = use_mut_ref(|| 0_u64);
    let key = FavouriteKey::new(props.kind, props.virtual_id);
    let is_favourite = ctx.as_ref().is_some_and(|c| c.is_favourite(props.kind, props.virtual_id));

    {
        let ctx = ctx.clone();
        let setter = rev.setter();
        let next_rev = Rc::clone(&next_rev);
        use_effect_with((ctx, key), move |(ctx, key)| {
            let sub_id = ctx.as_ref().map(|ctx| {
                if ctx.is_favourite(key.kind, key.virtual_id) != is_favourite {
                    let val = {
                        let mut guard = next_rev.borrow_mut();
                        *guard = guard.wrapping_add(1);
                        *guard
                    };
                    setter.set(val);
                }
                let setter = setter.clone();
                let next_rev = Rc::clone(&next_rev);
                ctx.subscribe_key(
                    *key,
                    Callback::from(move |_| {
                        let val = {
                            let mut guard = next_rev.borrow_mut();
                            *guard = guard.wrapping_add(1);
                            *guard
                        };
                        setter.set(val);
                    }),
                )
            });
            let cleanup_ctx = ctx.clone();
            move || {
                if let (Some(ctx), Some(id)) = (cleanup_ctx.as_ref(), sub_id) {
                    ctx.unsubscribe(id);
                }
            }
        });
    }

    let onclick = {
        let ctx = ctx.clone();
        use_callback((ctx, key), move |_: String, (ctx, key)| {
            if let Some(ctx) = ctx.as_ref() {
                ctx.toggle(key.kind, key.virtual_id);
            }
        })
    };

    if ctx.is_none() {
        return Html::default();
    }

    let icon = if is_favourite { "Star" } else { "StarOutline" };
    let title = if is_favourite {
        translate.t("LABEL.WEB_PLAYER_REMOVE_FAVOURITE")
    } else {
        translate.t("LABEL.WEB_PLAYER_ADD_FAVOURITE")
    };
    let aria_pressed = Some(if is_favourite { "true" } else { "false" }.to_string());
    let name = format!("favourite-{}-{}", props.kind.as_str(), props.virtual_id);
    let class = classes!("tp__web-favourite-button", is_favourite.then_some("active"), props.class.clone()).to_string();

    html! {
        <TextButton {name} {icon} {title} {class} {aria_pressed} {onclick} />
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::model::PlayerFavouriteItemDto;

    fn fav_item(kind: PlayerFavouriteKind, virtual_id: u32) -> PlayerFavouriteItemDto {
        PlayerFavouriteItemDto {
            kind,
            virtual_id,
            name: format!("Item {virtual_id}"),
            logo: String::new(),
            group: "Group".to_string(),
            added_at: 1,
        }
    }

    fn fav_page(items: Vec<PlayerFavouriteItemDto>, next_offset: Option<usize>) -> PlayerFavouritesPageDto {
        PlayerFavouritesPageDto { items, next_offset }
    }

    #[test]
    fn quick_clicks_keep_last_wish_after_one_request_at_a_time() {
        let mut model = FavouritesModel::new();
        model.finish_initial_load();
        let key = FavouriteKey::new(PlayerFavouriteKind::Movie, 10);

        // First click starts PUT, second click queues DELETE without starting a second request.
        assert_eq!(model.toggle(key), Some(true));
        assert!(model.is_favourite(key));
        assert_eq!(model.toggle(key), None);
        assert!(!model.is_favourite(key));

        // Third click updates the newest wish back to PUT; still no concurrent request.
        assert_eq!(model.toggle(key), None);
        assert!(model.is_favourite(key));

        // Fourth click returns the newest wish to DELETE.
        assert_eq!(model.toggle(key), None);
        assert!(!model.is_favourite(key));

        // First PUT finishes -> now the queued DELETE runs.
        assert_eq!(model.finish_success(key, true), FinishOutcome::NextRequest(false));
        assert!(!model.is_favourite(key));

        // Queued DELETE finishes -> settled in the state of the last click.
        assert_eq!(model.finish_success(key, false), FinishOutcome::Settled { displayed_changed: false });
        assert!(!model.is_favourite(key));
    }

    #[test]
    fn refused_change_rolls_back_to_server_state_and_signals_toast() {
        let mut model = FavouritesModel::new();
        model.finish_initial_load();
        let key = FavouriteKey::new(PlayerFavouriteKind::Live, 7);

        assert_eq!(model.toggle(key), Some(true));
        assert!(model.is_favourite(key));
        assert_eq!(model.live_count(), 1);

        assert_eq!(model.finish_error(key), ErrorOutcome { displayed_changed: true, show_toast: true });
        assert!(!model.is_favourite(key));
        assert_eq!(model.live_count(), 0);
    }

    #[test]
    fn refused_change_after_immediate_undo_skips_redundant_toast() {
        let mut model = FavouritesModel::new();
        model.finish_initial_load();
        let key = FavouriteKey::new(PlayerFavouriteKind::Series, 15);

        assert_eq!(model.toggle(key), Some(true));
        assert_eq!(model.toggle(key), None);
        assert_eq!(model.finish_error(key), ErrorOutcome { displayed_changed: false, show_toast: false });
        assert!(!model.is_favourite(key));
    }

    #[test]
    fn initial_load_pages_until_end_and_stops_at_server_limit() {
        let mut model = FavouritesModel::new();
        let first_batch = (1..=600).map(|id| fav_item(PlayerFavouriteKind::Live, id)).collect();
        let first_outcome = model.apply_initial_page(0, &fav_page(first_batch, Some(600)));
        assert_eq!(first_outcome.changed_keys.len(), 600);
        assert_eq!(first_outcome.next_offset, Some(600));

        // Even if the server reports another next_offset, loading stops at MAX_FAVOURITES (1000).
        let second_batch = (601..=1100).map(|id| fav_item(PlayerFavouriteKind::Movie, id)).collect();
        let second_outcome = model.apply_initial_page(600, &fav_page(second_batch, Some(1100)));
        assert_eq!(second_outcome.changed_keys.len(), 400);
        assert_eq!(second_outcome.next_offset, None);
        assert!(!model.initial_load_active());
        assert!(model.is_favourite(FavouriteKey::new(PlayerFavouriteKind::Movie, 1000)));
        assert!(!model.is_favourite(FavouriteKey::new(PlayerFavouriteKind::Movie, 1001)));
    }

    #[test]
    fn user_click_during_initial_load_is_not_overwritten_by_arriving_page() {
        let mut model = FavouritesModel::new();
        let clicked = FavouriteKey::new(PlayerFavouriteKind::Live, 5);
        assert_eq!(model.toggle(clicked), Some(true));
        assert_eq!(model.finish_success(clicked, true), FinishOutcome::Settled { displayed_changed: false });

        // User removes it before initial load page arrives.
        assert_eq!(model.toggle(clicked), Some(false));
        assert_eq!(model.finish_success(clicked, false), FinishOutcome::Settled { displayed_changed: false });

        let page = fav_page(vec![fav_item(PlayerFavouriteKind::Live, 5), fav_item(PlayerFavouriteKind::Live, 6)], None);
        let outcome = model.apply_initial_page(0, &page);
        assert_eq!(outcome.changed_keys, vec![FavouriteKey::new(PlayerFavouriteKind::Live, 6)]);
        assert!(!model.is_favourite(clicked));
        assert!(model.is_favourite(FavouriteKey::new(PlayerFavouriteKind::Live, 6)));
    }

    #[test]
    fn the_toggle_machine_runs_on_team_keys_too() {
        let mut model: ToggleModel<String> = ToggleModel::new();
        let key = "espn:football:12".to_string();

        // The initial server list marks the team, a click during the load is not overwritten.
        assert_eq!(model.toggle(&key), Some(true));
        assert_eq!(model.finish_success(&key, true), FinishOutcome::Settled { displayed_changed: false });
        assert_eq!(model.apply_server_keys([key.clone()]), Vec::<String>::new());
        model.finish_initial_load();
        assert!(model.is_favourite(&key));

        // Quick clicks queue without a second request; a refusal returns to the server state.
        assert_eq!(model.toggle(&key), Some(false));
        assert_eq!(model.toggle(&key), None);
        assert!(model.is_favourite(&key));
        assert_eq!(model.finish_success(&key, false), FinishOutcome::NextRequest(true));
        assert_eq!(model.finish_error(&key), ErrorOutcome { displayed_changed: true, show_toast: true });
        assert!(!model.is_favourite(&key), "the refused re-add rolls back to the confirmed removal");
    }

    #[test]
    fn a_write_that_fails_after_the_load_restores_the_loaded_baseline() {
        let mut model: ToggleModel<String> = ToggleModel::new();
        let key = "espn:football:12".to_string();

        // The click starts its write while the server list is still loading.
        assert_eq!(model.toggle(&key), Some(true));
        assert!(model.is_favourite(&key));

        // The loaded list names the team: the baseline learns it, the display stays optimistic.
        assert_eq!(model.apply_server_keys([key.clone()]), Vec::<String>::new());
        assert!(model.is_favourite(&key));
        model.finish_initial_load();

        // The write fails: the loaded baseline is shown again, not the pre-load empty state.
        assert_eq!(model.finish_error(&key), ErrorOutcome { displayed_changed: false, show_toast: true });
        assert!(model.is_favourite(&key), "the refused write restores the loaded favourite");
    }

    #[test]
    fn a_completed_write_during_load_wins_over_the_arriving_list() {
        let mut model: ToggleModel<String> = ToggleModel::new();
        let key = "espn:football:12".to_string();

        assert_eq!(model.toggle(&key), Some(true));
        assert_eq!(model.finish_success(&key, true), FinishOutcome::Settled { displayed_changed: false });
        assert_eq!(model.toggle(&key), Some(false));
        assert_eq!(model.finish_success(&key, false), FinishOutcome::Settled { displayed_changed: false });

        // The arriving list is older than the two completed writes: neither display nor baseline moves.
        assert_eq!(model.apply_server_keys([key.clone()]), Vec::<String>::new());
        model.finish_initial_load();
        assert!(!model.is_favourite(&key));

        assert_eq!(model.toggle(&key), Some(true));
        model.finish_error(&key);
        assert!(!model.is_favourite(&key), "the refusal restores the completed removal");
    }

    #[test]
    fn a_completed_removal_during_load_wins_over_a_list_arriving_behind_a_new_write() {
        let mut model: ToggleModel<String> = ToggleModel::new();
        let key = "espn:football:12".to_string();

        assert_eq!(model.toggle(&key), Some(true));
        assert_eq!(model.finish_success(&key, true), FinishOutcome::Settled { displayed_changed: false });
        assert_eq!(model.toggle(&key), Some(false));
        assert_eq!(model.finish_success(&key, false), FinishOutcome::Settled { displayed_changed: false });
        assert_eq!(model.toggle(&key), Some(true), "a new write is pending behind the load");

        // The delayed list still names the key, but the completed removal is newer.
        assert_eq!(model.apply_server_keys([key.clone()]), Vec::<String>::new());
        model.finish_initial_load();

        assert_eq!(model.finish_error(&key), ErrorOutcome { displayed_changed: true, show_toast: true });
        assert!(!model.is_favourite(&key), "the refusal restores the completed removal, not the arriving list");
    }

    #[test]
    fn a_refused_click_during_the_first_load_keeps_the_stored_favourite() {
        let mut model = FavouritesModel::new();
        let key = FavouriteKey::new(PlayerFavouriteKind::Movie, 7);
        assert_eq!(model.toggle(key), Some(true));
        model.finish_error(key);
        assert!(!model.is_favourite(key));
        model.apply_initial_page(0, &fav_page(vec![fav_item(key.kind, 7)], None));
        assert!(model.is_favourite(key));
    }
}
