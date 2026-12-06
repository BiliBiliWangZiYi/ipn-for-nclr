//! Inventory Profiles Next for Horizon: sort and move stacks in bulk.
//!
//! The original (blackd's Inventory Profiles Next) sorts, moves and drops
//! through Minecraft's own container clicks, wrapped in a rule pipeline. This
//! port keeps the sorting and the bulk moves that the Horizon API exposes, and
//! adds buttons to the inventory screen to run them.
//!
//! A sort is a sequence of two-slot swaps. Each swap is the three picks a
//! player makes: take the first stack up, click the second slot to exchange,
//! put the carried stack (the old second) back into the first slot. The engine
//! carries the stack between clicks exactly as it does for a player, so stacks
//! that do not fully merge stay where the player put them.

use mod_api::{
    ClientHost, ClientTickPreEvent, ConfigPath, Flow, Hooks, Identifier, ItemStack, MenuClick,
    MenuRef, MenuSlotKind, MouseButton, Registrar, RegistrationContext,
    ScreenMouseButtonPressedPreEvent, ScreenRenderPostEvent, Tag,
};
use sort::{Facts, RuleSet, SortMode};
use std::collections::HashSet;
use std::sync::Mutex;

mod sort;

/// Where the mod keeps locks, the chosen sort rule and the saved equipment.
/// Lines: `sort\t<preset>`, `sort_rules\t<DSL>`, `lock\t<key>`, `equip\t<index>\t<id>`.
/// The DSL text can be edited by hand; an invalid rule list falls back to the preset.
const STATE_FILE: &str = "ipn-state.txt";

/// The buttons' rectangles, `[x, y, w, h]`, in GUI pixels at the top left.
const SORT: [f32; 4] = [8.0, 8.0, 46.0, 20.0];
const MOVE: [f32; 4] = [58.0, 8.0, 46.0, 20.0];
const DROP: [f32; 4] = [108.0, 8.0, 46.0, 20.0];
const LOCK: [f32; 4] = [8.0, 32.0, 46.0, 20.0];
const RULE: [f32; 4] = [58.0, 32.0, 46.0, 20.0];
const SAVE_EQUIP: [f32; 4] = [108.0, 32.0, 46.0, 20.0];
const LOAD_EQUIP: [f32; 4] = [158.0, 32.0, 46.0, 20.0];

/// Player inventory indices the sort and the bulk actions may touch: the main
/// 3x9 grid. Hotbar, armour and the off hand are left alone.
const MAIN_FIRST: u32 = 9;
const MAIN_LAST: u32 = 35;
/// Player inventory indices that hold equipment: armour (36..=39) and off hand.
const EQUIP_FIRST: u32 = 36;
const EQUIP_LAST: u32 = 40;

/// One sortable group of slots, with a stable key for each slot's lock.
struct Region {
    /// Whether this is the player's main inventory rather than the container.
    player: bool,
    /// `(menu-order slot, lock key)` pairs in ascending menu order.
    slots: Vec<(usize, String)>,
}

#[derive(Default)]
struct State {
    loaded: bool,
    /// Stable keys of locked slots, e.g. `p:12` or `s:minecraft:generic_9x3:4`.
    locks: HashSet<String>,
    /// The preset shown on the rule button; custom rule text overrides it.
    mode: SortMode,
    /// The active sort rule DSL, persisted as `sort_rules` in the data file.
    rules: String,
    /// Whether `rules` is custom text rather than one of the three presets.
    custom: bool,
    /// Whether the next inventory-slot click toggles a lock.
    lock_mode: bool,
    /// The open menu's type, so container locks do not leak between menus.
    menu: Option<String>,
    /// Saved equipment as `(player inventory index, item id)` pairs.
    equip: Vec<(u32, Option<String>)>,
}

#[derive(Default)]
pub struct Ipn {
    /// The action to run on the next client tick, outside the click hook. A
    /// click may not touch the menu itself: the engine refuses clicks started
    /// inside a click.
    pending: Mutex<Option<Pending>>,
    state: Mutex<State>,
}

#[derive(Clone, Copy)]
enum Pending {
    Sort,
    /// Shift-click every non-empty, unlocked main-inventory slot, moving each
    /// into the open container (or back, when the menu is the player's own).
    MoveAll,
    /// Throw every non-empty, unlocked main-inventory slot.
    DropAll,
    SaveEquip,
    LoadEquip,
}

#[mod_api::horizon_mod]
impl Hooks for Ipn {
    fn register(&self, _: &mut dyn Registrar, _: &RegistrationContext) {}

    /// A press on a button queues the matching action; everything else passes.
    fn screen_mouse_button_pressed_pre(
        &self,
        host: &dyn ClientHost,
        event: &mut ScreenMouseButtonPressedPreEvent<'_>,
    ) -> Flow {
        if event.screen.id != "inventory" || event.button != 0 {
            return Flow::Continue;
        }
        self.load(host);
        self.track_menu(event.screen.menu);
        let at = event.screen.mouse;
        let action = if Self::within(SORT, at) {
            Some(Pending::Sort)
        } else if Self::within(MOVE, at) {
            Some(Pending::MoveAll)
        } else if Self::within(DROP, at) {
            Some(Pending::DropAll)
        } else if Self::within(SAVE_EQUIP, at) {
            Some(Pending::SaveEquip)
        } else if Self::within(LOAD_EQUIP, at) {
            Some(Pending::LoadEquip)
        } else {
            None
        };
        if let Some(action) = action {
            *self.pending.lock().unwrap() = Some(action);
            return Flow::Cancel;
        }
        if Self::within(LOCK, at) {
            let mut state = self.state.lock().unwrap();
            state.lock_mode = !state.lock_mode;
            return Flow::Cancel;
        }
        if Self::within(RULE, at) {
            let mut state = self.state.lock().unwrap();
            state.mode = state.mode.next();
            state.rules = state.mode.dsl().to_owned();
            state.custom = false;
            let mode = state.mode;
            drop(state);
            self.save(host, mode);
            return Flow::Cancel;
        }
        if !self.state.lock().unwrap().lock_mode {
            return Flow::Continue;
        }
        // In lock mode a click on an actual slot toggles its lock. Slots are
        // found by their GUI boxes, never by menu order: the two differ.
        let Some(player) = host.local_player() else {
            return Flow::Continue;
        };
        let Some(menu) = player.container_menu(host) else {
            return Flow::Continue;
        };
        let Some(kinds) = menu.slot_kinds(host) else {
            return Flow::Continue;
        };
        let Some(slot) = Self::slot_at(host, at) else {
            return Flow::Continue;
        };
        let menu_type = self.state.lock().unwrap().menu.clone();
        let key = Self::slot_key(&kinds, slot, menu_type.as_deref());
        let mut state = self.state.lock().unwrap();
        if !state.locks.remove(&key) {
            state.locks.insert(key);
        }
        drop(state);
        let mode = self.state.lock().unwrap().mode;
        self.save(host, mode);
        Flow::Cancel
    }

    /// Runs a queued action outside the click that asked for it.
    fn client_tick_pre(&self, host: &mut dyn ClientHost, _: &mut ClientTickPreEvent) {
        let Some(action) = self.pending.lock().unwrap().take() else {
            return;
        };
        self.load(host);
        match action {
            Pending::Sort => self.sort_regions(host),
            Pending::MoveAll => self.bulk_clicks(host, true),
            Pending::DropAll => self.bulk_clicks(host, false),
            Pending::SaveEquip => self.save_equip(host),
            Pending::LoadEquip => self.load_equip(host),
        }
    }

    /// Draws the buttons, and outlines locked slots while in lock mode.
    fn screen_render_post(&self, host: &dyn ClientHost, event: &mut ScreenRenderPostEvent<'_>) {
        if event.screen.id != "inventory" {
            return;
        }
        self.track_menu(event.screen.menu);
        let (lock_mode, rule_label, menu_type) = {
            let state = self.state.lock().unwrap();
            let label = if state.custom {
                "自定义"
            } else {
                state.mode.label()
            };
            (state.lock_mode, label, state.menu.clone())
        };
        let mouse = event.screen.mouse;
        for (rect, label) in [
            (SORT, "整理"),
            (MOVE, "移动"),
            (DROP, "丢弃"),
            (LOCK, if lock_mode { "锁定中" } else { "锁定" }),
            (RULE, rule_label),
            (SAVE_EQUIP, "存装"),
            (LOAD_EQUIP, "换装"),
        ] {
            let hover = Self::within(rect, mouse);
            let argb = if hover { 0xff_7a_7a_7a } else { 0xff_4a_4a_4a };
            event.draw.fill(rect, argb);
            event
                .draw
                .text(label, [rect[0] + 7.0, rect[1] + 4.0], 0xff_ff_ff_ff, false);
        }
        if !lock_mode {
            return;
        }
        let Some(player) = host.local_player() else {
            return;
        };
        let Some(menu) = player.container_menu(host) else {
            return;
        };
        let (Some(kinds), Some(boxes)) = (menu.slot_kinds(host), menu.slot_boxes(host)) else {
            return;
        };
        let locks = self.state.lock().unwrap().locks.clone();
        let color = 0xff_ff_44_44;
        for (slot, box_) in boxes.iter().enumerate() {
            let Some([x, y, w, h]) = *box_ else {
                continue;
            };
            if !locks.contains(&Self::slot_key(&kinds, slot, menu_type.as_deref())) {
                continue;
            }
            event.draw.fill([x, y, w, 2.0], color);
            event.draw.fill([x, y + h - 2.0, w, 2.0], color);
            event.draw.fill([x, y, 2.0, h], color);
            event.draw.fill([x + w - 2.0, y, 2.0, h], color);
        }
    }
}

impl Ipn {
    fn within(r: [f32; 4], at: [f32; 2]) -> bool {
        at[0] >= r[0] && at[0] <= r[0] + r[2] && at[1] >= r[1] && at[1] <= r[1] + r[3]
    }

    /// Loads the persisted state once, on the first hook that needs it.
    fn load(&self, host: &dyn ClientHost) {
        let mut state = self.state.lock().unwrap();
        if state.loaded {
            return;
        }
        state.loaded = true;
        let Ok(path) = ConfigPath::new(STATE_FILE) else {
            return;
        };
        let Ok(bytes) = host.data_files().read(&path) else {
            return;
        };
        let Ok(text) = String::from_utf8(bytes) else {
            return;
        };
        let mut saved_mode = None;
        let mut saved_rules = None;
        for line in text.lines() {
            let mut parts = line.split('\t');
            match parts.next() {
                Some("sort") => {
                    saved_mode = parts.next().and_then(SortMode::parse);
                }
                Some("sort_rules") => {
                    saved_rules = parts.next().map(str::to_owned);
                }
                Some("lock") => {
                    if let Some(key) = parts.next() {
                        state.locks.insert(key.to_owned());
                    }
                }
                Some("equip") => {
                    if let (Some(index), Some(id)) = (parts.next(), parts.next())
                        && let Ok(index) = index.parse::<u32>()
                    {
                        state
                            .equip
                            .push((index, (!id.is_empty()).then(|| id.to_owned())));
                    }
                }
                _ => {}
            }
        }
        if let Some(mode) = saved_mode {
            state.mode = mode;
        }
        state.rules = state.mode.dsl().to_owned();
        if let Some(text) = saved_rules
            && RuleSet::parse(&text).is_ok()
        {
            state.rules = text;
            state.custom = true;
        }
    }

    /// Writes the state back to the mod's bulk-data file.
    fn save(&self, host: &dyn ClientHost, mode: SortMode) {
        let state = self.state.lock().unwrap();
        let mut text = format!("sort\t{}\n", mode.name());
        text.push_str(&format!("sort_rules\t{}\n", state.rules));
        for key in &state.locks {
            text.push_str("lock\t");
            text.push_str(key);
            text.push('\n');
        }
        for (index, id) in &state.equip {
            text.push_str(&format!(
                "equip\t{index}\t{}\n",
                id.as_deref().unwrap_or("")
            ));
        }
        drop(state);
        if let Ok(path) = ConfigPath::new(STATE_FILE) {
            let _ = host.data_files().write(&path, text.as_bytes());
        }
    }

    /// Remembers the type of the open menu while the screen is up.
    fn track_menu(&self, menu: Option<&str>) {
        let mut state = self.state.lock().unwrap();
        if state.menu.as_deref() != menu {
            state.menu = menu.map(str::to_owned);
        }
    }

    /// A stable lock key. Player slots use the player's inventory index, which
    /// does not move with the menu; container slots use their menu type and
    /// menu slot index, so a chest's slot 4 is not a furnace's slot 4.
    fn slot_key(kinds: &[MenuSlotKind], slot: usize, menu: Option<&str>) -> String {
        match kinds.get(slot) {
            Some(MenuSlotKind::Player(index)) => format!("p:{index}"),
            _ => format!("s:{}:{}", menu.unwrap_or("inventory"), slot),
        }
    }

    /// The menu slot whose GUI box contains `at`, if there is one.
    fn slot_at(host: &dyn ClientHost, at: [f32; 2]) -> Option<usize> {
        let player = host.local_player()?;
        let menu = player.container_menu(host)?;
        let boxes = menu.slot_boxes(host)?;
        boxes
            .iter()
            .position(|box_| box_.is_some_and(|r| Self::within(r, at)))
    }

    /// The sortable groups of the open menu: the container's storage and the
    /// player's main inventory, both derived from the slot roles, never from
    /// hard-coded menu ranges.
    fn regions(host: &dyn ClientHost, menu_type: Option<&str>) -> Option<(MenuRef, Vec<Region>)> {
        let player = host.local_player()?;
        let menu = player.container_menu(host)?;
        let kinds = menu.slot_kinds(host)?;
        let mut container = Vec::new();
        let mut main = Vec::new();
        for (slot, kind) in kinds.iter().enumerate() {
            match kind {
                MenuSlotKind::Storage => {
                    container.push((slot, Self::slot_key(&kinds, slot, menu_type)));
                }
                MenuSlotKind::Player(index) if (*index >= MAIN_FIRST && *index <= MAIN_LAST) => {
                    main.push((slot, Self::slot_key(&kinds, slot, menu_type)));
                }
                _ => {}
            }
        }
        let mut regions = Vec::new();
        if !container.is_empty() {
            regions.push(Region {
                player: false,
                slots: container,
            });
        }
        if !main.is_empty() {
            regions.push(Region {
                player: true,
                slots: main,
            });
        }
        Some((menu, regions))
    }

    /// Reads the field values the rule comparator needs but cannot fetch from
    /// a host itself: tag membership, enchantment levels and the NBT patch.
    fn facts(
        host: &dyn ClientHost,
        stack: &ItemStack,
        tags: &[&str],
        enchant: bool,
        nbt: bool,
    ) -> Facts {
        let mut facts = Facts::default();
        if !tags.is_empty() {
            let tags_service = host.tags();
            for name in tags {
                let member = Identifier::parse(name)
                    .ok()
                    .and_then(|id| {
                        let item = host.item_key(&id)?;
                        let tag = tags_service.key(&id)?;
                        tags_service.is_in_tag(item, tag)
                    })
                    .unwrap_or(false);
                facts.tags.push(((*name).to_owned(), Some(member)));
            }
        }
        let patch = if enchant || nbt {
            stack.components().map(|components| components.as_nbt())
        } else {
            None
        };
        if enchant && let Some(patch) = patch {
            for (name, value) in patch {
                if name.to_string_lossy() != "minecraft:enchantments" {
                    continue;
                }
                let Tag::Compound(levels) = value else {
                    continue;
                };
                for (name, level) in levels {
                    let level = match level {
                        Tag::Byte(v) => i32::from(*v),
                        Tag::Short(v) => i32::from(*v),
                        Tag::Int(v) => *v,
                        Tag::Long(v) => i32::try_from(*v).unwrap_or(i32::MAX),
                        _ => 0,
                    };
                    if level > 0 {
                        facts.enchants.push((name.to_string_lossy(), level as u32));
                    }
                }
            }
        }
        if nbt {
            if let Some(patch) = patch {
                facts.nbt = nbt_text(&Tag::Compound(patch.clone()));
                for (name, value) in patch {
                    facts
                        .nbt_components
                        .push((name.to_string_lossy(), nbt_text(value)));
                }
            } else {
                facts.nbt = "{}".to_owned();
            }
        }
        facts
    }

    /// Sorts the container and the player's main inventory separately.
    fn sort_regions(&self, host: &mut dyn ClientHost) {
        let (rules_text, mode, locks, menu_type) = {
            let state = self.state.lock().unwrap();
            (
                state.rules.clone(),
                state.mode,
                state.locks.clone(),
                state.menu.clone(),
            )
        };
        // A hand-edited, invalid data file falls back to the classic preset.
        let rules = RuleSet::parse(&rules_text)
            .unwrap_or_else(|_| RuleSet::parse(mode.dsl()).expect("preset DSL is valid"));
        let tag_names = rules.tag_names();
        let want_enchant = rules.uses_enchant();
        let want_nbt = rules.uses_nbt();
        let Some((menu, regions)) = Self::regions(host, menu_type.as_deref()) else {
            return;
        };
        for region in regions {
            let mut stacks: Vec<sort::Slot> = Vec::new();
            for &(index, ref key) in &region.slots {
                if locks.contains(key) {
                    continue;
                }
                let slot = match menu.slot(host, index).flatten() {
                    Some(stack) if stack.count() > 0 => sort::Slot {
                        index,
                        item: Some(stack.item().id(host)),
                        count: stack.count(),
                        facts: Self::facts(host, &stack, &tag_names, want_enchant, want_nbt),
                    },
                    _ => sort::Slot {
                        index,
                        ..Default::default()
                    },
                };
                stacks.push(slot);
            }
            if stacks.len() < 2 {
                continue;
            }
            sort::sort_slots_with_rules(&mut stacks, &rules);
            let desired: Vec<usize> = stacks.iter().map(|s| s.index).collect();
            let mut order: Vec<usize> = stacks.iter().map(|s| s.index).collect();
            for (position, &slot) in order.clone().iter().enumerate() {
                let wanted = desired[position];
                if slot == wanted {
                    continue;
                }
                if let Some(at) = order.iter().position(|&s| s == wanted) {
                    Self::swap(host, &menu, slot, wanted);
                    order.swap(position, at);
                }
            }
        }
    }

    /// Quick-moves or drops every occupied, unlocked main-inventory slot.
    fn bulk_clicks(&self, host: &mut dyn ClientHost, quick_move: bool) {
        let (locks, menu_type) = {
            let state = self.state.lock().unwrap();
            (state.locks.clone(), state.menu.clone())
        };
        let Some((menu, regions)) = Self::regions(host, menu_type.as_deref()) else {
            return;
        };
        let mut clicks = Vec::new();
        for region in regions {
            if !region.player {
                continue;
            }
            for (slot, key) in region.slots {
                if locks.contains(&key) || menu.slot(host, slot).flatten().is_none() {
                    continue;
                }
                clicks.push(if quick_move {
                    MenuClick::QuickMove { slot }
                } else {
                    MenuClick::Throw {
                        slot,
                        whole_stack: true,
                    }
                });
            }
        }
        if !clicks.is_empty() {
            menu.click(host, &clicks);
        }
    }

    /// Remembers the item id in each equipment slot of the player.
    fn save_equip(&self, host: &mut dyn ClientHost) {
        let Some(player) = host.local_player() else {
            return;
        };
        let Some(menu) = player.container_menu(host) else {
            return;
        };
        let Some(kinds) = menu.slot_kinds(host) else {
            return;
        };
        let mut equip = Vec::new();
        for (slot, kind) in kinds.iter().enumerate() {
            if let MenuSlotKind::Player(index) = kind
                && (*index >= EQUIP_FIRST && *index <= EQUIP_LAST)
            {
                let id = menu
                    .slot(host, slot)
                    .flatten()
                    .map(|stack| stack.item().id(host));
                equip.push((*index, id));
            }
        }
        let mut state = self.state.lock().unwrap();
        state.equip = equip;
        let mode = state.mode;
        drop(state);
        self.save(host, mode);
    }

    /// Puts the saved items back into their equipment slots, taking the
    /// matching stack out of the main inventory when needed.
    fn load_equip(&self, host: &mut dyn ClientHost) {
        let (equip, locks) = {
            let state = self.state.lock().unwrap();
            (state.equip.clone(), state.locks.clone())
        };
        if equip.is_empty() {
            return;
        }
        let Some(player) = host.local_player() else {
            return;
        };
        let Some(menu) = player.container_menu(host) else {
            return;
        };
        let Some(kinds) = menu.slot_kinds(host) else {
            return;
        };
        for (slot, kind) in kinds.iter().enumerate() {
            let MenuSlotKind::Player(index) = kind else {
                continue;
            };
            if *index < EQUIP_FIRST || *index > EQUIP_LAST {
                continue;
            }
            let saved = equip
                .iter()
                .find(|(i, _)| i == index)
                .and_then(|(_, id)| id.as_deref());
            let current = menu
                .slot(host, slot)
                .flatten()
                .map(|stack| stack.item().id(host));
            if saved == current.as_deref() {
                continue;
            }
            match saved {
                Some(id) => {
                    let source = kinds.iter().enumerate().find(|(source, kind)| {
                        matches!(kind, MenuSlotKind::Player(i) if *i >= MAIN_FIRST && *i <= MAIN_LAST)
                            && *source != slot
                            && !locks.contains(&Self::slot_key(&kinds, *source, None))
                            && menu
                                .slot(host, *source)
                                .flatten()
                                .is_some_and(|stack| stack.item().id(host) == id)
                    });
                    if let Some((source, _)) = source {
                        Self::swap(host, &menu, source, slot);
                    }
                }
                None => {
                    let target = kinds.iter().enumerate().find(|(target, kind)| {
                        matches!(kind, MenuSlotKind::Player(i) if *i >= MAIN_FIRST && *i <= MAIN_LAST)
                            && !locks.contains(&Self::slot_key(&kinds, *target, None))
                            && menu.slot(host, *target).flatten().is_none()
                    });
                    if let Some((target, _)) = target {
                        Self::swap(host, &menu, slot, target);
                    }
                }
            }
        }
    }

    /// Exchanges the stacks in menu slots `a` and `b` with three picks.
    fn swap(host: &mut dyn ClientHost, menu: &MenuRef, a: usize, b: usize) {
        if a == b {
            return;
        }
        let clicks = [
            MenuClick::Pickup {
                slot: Some(a),
                button: MouseButton::Left,
            },
            MenuClick::Pickup {
                slot: Some(b),
                button: MouseButton::Left,
            },
            MenuClick::Pickup {
                slot: Some(a),
                button: MouseButton::Left,
            },
        ];
        menu.click(host, &clicks);
    }
}

/// Renders an NBT value as a stable string so `nbt` rules have a scalar to
/// compare. The component patch is a `BTreeMap`, so its iteration order is
/// deterministic. Floats and doubles use their IEEE bit patterns.
fn nbt_text(tag: &Tag) -> String {
    match tag {
        Tag::End => "end".to_owned(),
        Tag::Byte(v) => format!("b{v}"),
        Tag::Short(v) => format!("s{v}"),
        Tag::Int(v) => format!("i{v}"),
        Tag::Long(v) => format!("l{v}"),
        Tag::Float(v) => format!("f{v:08x}"),
        Tag::Double(v) => format!("d{v:016x}"),
        Tag::ByteArray(v) => format!(
            "B[{}]",
            v.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(",")
        ),
        Tag::String(v) => format!("\"{}\"", v.to_string_lossy()),
        Tag::List(v) => format!("[{}]", v.iter().map(nbt_text).collect::<Vec<_>>().join(",")),
        Tag::Compound(v) => format!(
            "{{{}}}",
            v.iter()
                .map(|(key, value)| format!("{}:{}", key.to_string_lossy(), nbt_text(value)))
                .collect::<Vec<_>>()
                .join(",")
        ),
        Tag::IntArray(v) => format!(
            "I[{}]",
            v.iter().map(i32::to_string).collect::<Vec<_>>().join(",")
        ),
        Tag::LongArray(v) => format!(
            "L[{}]",
            v.iter().map(i64::to_string).collect::<Vec<_>>().join(",")
        ),
    }
}
