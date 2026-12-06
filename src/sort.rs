//! The sort core: how Inventory Profiles Next orders the stacks in a container.
//!
//! Sorting is driven by a small rule DSL, a comma/semicolon separated list of
//! `field[:direction]` terms. The fields are `id`, `namespace`, `count`,
//! `tag[...]`, `enchant[...]` and `nbt[...]`; the directions are `asc` and
//! `desc` (`asc` when omitted). Rules are compared left to right, the first
//! difference decides, and empty slots always sink to the end.
//!
//! Examples:
//! - `namespace:asc, id:asc, count:desc`
//! - `tag[minecraft:planks]:desc, count:desc`
//! - `enchant[minecraft:sharpness]:desc, id:asc`
//! - `nbt[minecraft:damage]:asc`
//!
//! `tag` takes a tag id. `enchant` takes an enchantment id, or none to sort by
//! the sum of all enchantment levels. `nbt` takes a component id, or none to
//! sort by the whole component patch. Values that are absent on a stack read as
//! false / zero / empty string, so `desc` puts enchanted or tagged stacks first.

use std::cmp::Ordering;

/// Extra values read from a stack for the tag, enchantment and NBT rules.
/// The host cannot be called from the comparator, so they are snapshotted once
/// per slot before sorting.
#[derive(Clone, Debug, Default)]
pub struct Facts {
    /// `(tag id, membership)`; membership is `false` when the tag is unknown
    /// or the client has not received it yet.
    pub tags: Vec<(String, Option<bool>)>,
    /// `(enchantment id, level)` pairs present on the stack.
    pub enchants: Vec<(String, u32)>,
    /// Canonical string of the whole component patch.
    pub nbt: String,
    /// `(component id, canonical string)` pairs for individual components.
    pub nbt_components: Vec<(String, String)>,
}

/// A snapshot of one stack, enough to decide its place without touching the menu.
#[derive(Clone, Debug, Default)]
pub struct Slot {
    /// The menu-order slot index this stack sits in.
    pub index: usize,
    /// The item's full id, e.g. `minecraft:oak_planks`; `None` for an empty slot.
    pub item: Option<String>,
    /// The stack count, zero for an empty slot.
    pub count: u32,
    /// Values needed by the tag, enchantment and NBT fields.
    pub facts: Facts,
}

/// The three classic presets, kept as shortcuts for the rule button and for
/// data files written by older versions of this mod.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SortMode {
    /// `namespace:path`, then more of the same item first (the classic order).
    #[default]
    Id,
    /// More items first, then the full id.
    Count,
    /// Namespace first, then path, then count.
    Namespace,
}

impl SortMode {
    /// Stable name used in the data file.
    pub fn name(self) -> &'static str {
        match self {
            Self::Id => "id",
            Self::Count => "count",
            Self::Namespace => "namespace",
        }
    }

    /// Short label drawn on the rule button.
    pub fn label(self) -> &'static str {
        match self {
            Self::Id => "ID",
            Self::Count => "数量",
            Self::Namespace => "空间",
        }
    }

    /// The DSL text this preset is shorthand for.
    pub fn dsl(self) -> &'static str {
        match self {
            Self::Id => "id:asc, count:desc",
            Self::Count => "count:desc, id:asc",
            Self::Namespace => "namespace:asc, id:asc, count:desc",
        }
    }

    /// The next rule in the cycle.
    pub fn next(self) -> Self {
        match self {
            Self::Id => Self::Count,
            Self::Count => Self::Namespace,
            Self::Namespace => Self::Id,
        }
    }

    /// Reads a rule name, ignoring case and unknown names.
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "id" => Some(Self::Id),
            "count" => Some(Self::Count),
            "namespace" => Some(Self::Namespace),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Token {
    Word(String),
    Arg(String),
    Colon,
    Comma,
    Semi,
}

/// A hand-written tokenizer: brackets hold arguments (tag / enchantment /
/// component ids may themselves contain colons), `:` separates direction and
/// `,` / `;` separate rules. There are no external crates, wasm-safe.
fn tokenize(text: &str) -> Result<Vec<Token>, String> {
    let chars: Vec<char> = text.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        match c {
            ':' => {
                tokens.push(Token::Colon);
                i += 1;
            }
            ',' => {
                tokens.push(Token::Comma);
                i += 1;
            }
            ';' => {
                tokens.push(Token::Semi);
                i += 1;
            }
            '[' => {
                i += 1;
                let start = i;
                while i < chars.len() && chars[i] != ']' {
                    i += 1;
                }
                if i == chars.len() {
                    return Err("未闭合的方括号参数".to_owned());
                }
                let arg: String = chars[start..i].iter().collect::<String>().trim().to_owned();
                if arg.is_empty() {
                    return Err("方括号参数不能为空".to_owned());
                }
                tokens.push(Token::Arg(arg));
                i += 1;
            }
            ']' => return Err("多余的 ]".to_owned()),
            _ => {
                let start = i;
                while i < chars.len()
                    && !chars[i].is_whitespace()
                    && !matches!(chars[i], ':' | ',' | ';' | '[' | ']')
                {
                    i += 1;
                }
                tokens.push(Token::Word(chars[start..i].iter().collect()));
            }
        }
    }
    Ok(tokens)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Direction {
    Asc,
    Desc,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Field {
    Id,
    Namespace,
    Count,
    Tag(String),
    Enchant(Option<String>),
    Nbt(Option<String>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Rule {
    field: Field,
    direction: Direction,
}

/// A parsed sort rule list. Kept independent of the API so it can be unit
/// tested without a host; the stack values the rules need live in [`Facts`].
#[derive(Clone, Debug, Default)]
pub struct RuleSet {
    rules: Vec<Rule>,
}

impl RuleSet {
    /// Parses DSL text. Field and direction names are case-insensitive; the
    /// argument inside `[...]` is kept verbatim.
    pub fn parse(text: &str) -> Result<Self, String> {
        let tokens = tokenize(text)?;
        if tokens.is_empty() {
            return Err("排序规则为空".to_owned());
        }
        let mut rules = Vec::new();
        let mut i = 0;
        while i < tokens.len() {
            let Token::Word(raw_name) = &tokens[i] else {
                return Err(format!("位置 {i}: 期望字段名"));
            };
            let name = raw_name.to_ascii_lowercase();
            i += 1;
            let arg = if let Some(Token::Arg(value)) = tokens.get(i) {
                let value = value.clone();
                i += 1;
                Some(value)
            } else {
                None
            };
            let field = match name.as_str() {
                "id" | "namespace" | "count" => {
                    if arg.is_some() {
                        return Err(format!("字段 {name} 不接受方括号参数"));
                    }
                    match name.as_str() {
                        "id" => Field::Id,
                        "namespace" => Field::Namespace,
                        _ => Field::Count,
                    }
                }
                "tag" => Field::Tag(arg.ok_or_else(|| "tag 需要 tag[...] 参数".to_owned())?),
                "enchant" => Field::Enchant(arg),
                "nbt" => Field::Nbt(arg),
                _ => return Err(format!("未知字段 {name}")),
            };
            let direction = if matches!(tokens.get(i), Some(Token::Colon)) {
                i += 1;
                let Some(Token::Word(raw_dir)) = tokens.get(i) else {
                    return Err("方向缺失，应为 asc 或 desc".to_owned());
                };
                i += 1;
                match raw_dir.to_ascii_lowercase().as_str() {
                    "asc" => Direction::Asc,
                    "desc" => Direction::Desc,
                    other => return Err(format!("未知方向 {other}，应为 asc 或 desc")),
                }
            } else {
                Direction::Asc
            };
            rules.push(Rule { field, direction });
            match tokens.get(i) {
                None => break,
                Some(Token::Comma | Token::Semi) => i += 1,
                Some(_) => return Err(format!("位置 {i}: 期望规则分隔符 , 或 ;")),
            }
        }
        Ok(Self { rules })
    }

    /// Distinct tag ids the caller has to resolve on the host.
    pub fn tag_names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = Vec::new();
        for rule in &self.rules {
            if let Field::Tag(name) = &rule.field
                && !names.contains(&name.as_str())
            {
                names.push(name);
            }
        }
        names
    }

    /// Whether any rule needs enchantment data.
    pub fn uses_enchant(&self) -> bool {
        self.rules
            .iter()
            .any(|r| matches!(r.field, Field::Enchant(_)))
    }

    /// Whether any rule needs component/NBT data.
    pub fn uses_nbt(&self) -> bool {
        self.rules.iter().any(|r| matches!(r.field, Field::Nbt(_)))
    }

    /// Left-to-right comparison of two filled slots.
    fn compare(&self, a: &Slot, b: &Slot) -> Ordering {
        for rule in &self.rules {
            let order = compare_rule(a, b, rule);
            if order != Ordering::Equal {
                return order;
            }
        }
        Ordering::Equal
    }
}

fn compare_rule(a: &Slot, b: &Slot, rule: &Rule) -> Ordering {
    let order = match &rule.field {
        Field::Id => a.item.cmp(&b.item),
        Field::Namespace => {
            let (na, _) = split(a.item.as_deref().unwrap_or(""));
            let (nb, _) = split(b.item.as_deref().unwrap_or(""));
            na.cmp(nb)
        }
        Field::Count => a.count.cmp(&b.count),
        Field::Tag(name) => {
            let value = |slot: &Slot| {
                slot.facts
                    .tags
                    .iter()
                    .find(|(tag, _)| tag == name)
                    .and_then(|(_, member)| *member)
                    .unwrap_or(false)
            };
            value(a).cmp(&value(b))
        }
        Field::Enchant(key) => {
            let value = |slot: &Slot| -> u32 {
                match key {
                    Some(name) => slot
                        .facts
                        .enchants
                        .iter()
                        .find(|(enchant, _)| enchant == name)
                        .map(|(_, level)| *level)
                        .unwrap_or(0),
                    None => slot.facts.enchants.iter().map(|(_, level)| *level).sum(),
                }
            };
            value(a).cmp(&value(b))
        }
        Field::Nbt(path) => {
            // A borrowed &str from a closure confuses the lifetime checker;
            // name the helper as a fn so both operands borrow from the slots.
            fn nbt_value<'a>(slot: &'a Slot, path: &Option<String>) -> &'a str {
                match path {
                    Some(name) => slot
                        .facts
                        .nbt_components
                        .iter()
                        .find(|(component, _)| component == name)
                        .map(|(_, text)| text.as_str())
                        .unwrap_or(""),
                    None => slot.facts.nbt.as_str(),
                }
            }
            nbt_value(a, path).cmp(nbt_value(b, path))
        }
    };
    if rule.direction == Direction::Desc {
        order.reverse()
    } else {
        order
    }
}

/// Orders a slice of slots in place with one of the three classic presets.
#[cfg(test)]
pub fn sort_slots(slots: &mut [Slot], mode: SortMode) {
    let rules = RuleSet::parse(mode.dsl()).expect("preset DSL is valid");
    sort_slots_with_rules(slots, &rules);
}

/// Orders a slice of slots in place with a parsed rule list. Empty slots sink
/// to the end in every rule set.
pub fn sort_slots_with_rules(slots: &mut [Slot], rules: &RuleSet) {
    slots.sort_by(|a, b| match (a.item.as_deref(), b.item.as_deref()) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(_), Some(_)) => rules.compare(a, b),
    });
}

/// Splits `namespace:path`, leaving the whole string as the namespace when it
/// has no colon.
fn split(id: &str) -> (&str, &str) {
    id.split_once(':').unwrap_or((id, ""))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(index: usize, item: Option<&str>, count: u32) -> Slot {
        Slot {
            index,
            item: item.map(str::to_owned),
            count,
            ..Default::default()
        }
    }

    fn items(slots: &[Slot]) -> Vec<(Option<&str>, u32)> {
        slots.iter().map(|s| (s.item.as_deref(), s.count)).collect()
    }

    fn rules(text: &str) -> RuleSet {
        RuleSet::parse(text).unwrap_or_else(|error| panic!("{text}: {error}"))
    }

    #[test]
    fn groups_by_item_then_count() {
        let mut slots = vec![
            slot(0, Some("minecraft:dirt"), 1),
            slot(1, Some("minecraft:stone"), 64),
            slot(2, Some("minecraft:dirt"), 30),
            slot(3, Some("minecraft:stone"), 5),
            slot(4, None, 0),
        ];
        sort_slots(&mut slots, SortMode::Id);
        assert_eq!(
            items(&slots),
            vec![
                (Some("minecraft:dirt"), 30),
                (Some("minecraft:dirt"), 1),
                (Some("minecraft:stone"), 64),
                (Some("minecraft:stone"), 5),
                (None, 0),
            ]
        );
    }

    #[test]
    fn namespace_orders_before_path() {
        let mut slots = vec![
            slot(0, Some("twilightforest:ore_magnet"), 1),
            slot(1, Some("minecraft:zombie_spawn_egg"), 1),
            slot(2, Some("minecraft:apple"), 1),
        ];
        sort_slots(&mut slots, SortMode::Id);
        assert_eq!(
            items(&slots),
            vec![
                (Some("minecraft:apple"), 1),
                (Some("minecraft:zombie_spawn_egg"), 1),
                (Some("twilightforest:ore_magnet"), 1),
            ]
        );
    }

    #[test]
    fn count_mode_orders_by_stack_size() {
        let mut slots = vec![
            slot(0, Some("minecraft:dirt"), 4),
            slot(1, Some("minecraft:stone"), 64),
            slot(2, Some("minecraft:apple"), 32),
            slot(3, None, 0),
        ];
        sort_slots(&mut slots, SortMode::Count);
        assert_eq!(
            items(&slots),
            vec![
                (Some("minecraft:stone"), 64),
                (Some("minecraft:apple"), 32),
                (Some("minecraft:dirt"), 4),
                (None, 0),
            ]
        );
    }

    #[test]
    fn namespace_mode_groups_namespaces() {
        let mut slots = vec![
            slot(0, Some("twilightforest:apple"), 1),
            slot(1, Some("minecraft:zombie"), 1),
            slot(2, Some("minecraft:apple"), 1),
        ];
        sort_slots(&mut slots, SortMode::Namespace);
        assert_eq!(
            items(&slots),
            vec![
                (Some("minecraft:apple"), 1),
                (Some("minecraft:zombie"), 1),
                (Some("twilightforest:apple"), 1),
            ]
        );
    }

    #[test]
    fn empties_sink() {
        let mut slots = vec![
            slot(0, None, 0),
            slot(1, Some("minecraft:dirt"), 2),
            slot(2, None, 0),
        ];
        sort_slots(&mut slots, SortMode::Id);
        assert_eq!(slots[0].item.as_deref(), Some("minecraft:dirt"));
        assert!(slots[1].item.is_none());
        assert!(slots[2].item.is_none());
    }

    #[test]
    fn mode_round_trips_through_its_name() {
        for mode in [SortMode::Id, SortMode::Count, SortMode::Namespace] {
            assert_eq!(SortMode::parse(mode.name()), Some(mode));
            assert_eq!(mode.next().next().next(), mode);
            assert!(RuleSet::parse(mode.dsl()).is_ok());
        }
    }

    #[test]
    fn parses_presets_and_custom_rules() {
        let set = rules("Namespace:ASC , id , count:DESC");
        assert_eq!(set.rules.len(), 3);
        assert_eq!(set.rules[0].field, Field::Namespace);
        assert_eq!(set.rules[0].direction, Direction::Asc);
        assert_eq!(set.rules[2].field, Field::Count);
        assert_eq!(set.rules[2].direction, Direction::Desc);
        let set = rules("id;count");
        assert_eq!(set.rules.len(), 2);
    }

    #[test]
    fn parses_bracket_arguments_with_colons() {
        let set = rules(
            "tag[minecraft:planks]:desc; enchant[minecraft:sharpness]:desc, nbt[minecraft:damage]:asc",
        );
        assert_eq!(
            set.rules[0].field,
            Field::Tag("minecraft:planks".to_owned())
        );
        assert_eq!(
            set.rules[1].field,
            Field::Enchant(Some("minecraft:sharpness".to_owned()))
        );
        assert_eq!(
            set.rules[2].field,
            Field::Nbt(Some("minecraft:damage".to_owned()))
        );
        assert_eq!(set.tag_names(), vec!["minecraft:planks"]);
        assert!(set.uses_enchant());
        assert!(set.uses_nbt());
    }

    #[test]
    fn rejects_bad_rules() {
        assert!(RuleSet::parse("").is_err());
        assert!(RuleSet::parse("unknown:asc").is_err());
        assert!(RuleSet::parse("count:sideways").is_err());
        assert!(RuleSet::parse("id[foo]").is_err());
        assert!(RuleSet::parse("tag").is_err());
        assert!(RuleSet::parse("tag[minecraft:planks").is_err());
        assert!(RuleSet::parse("count asc").is_err());
    }

    #[test]
    fn custom_rule_order_changes_the_sort() {
        let mut slots = vec![
            slot(0, Some("minecraft:apple"), 2),
            slot(1, Some("minecraft:dirt"), 64),
            slot(2, Some("minecraft:stone"), 8),
        ];
        sort_slots_with_rules(&mut slots, &rules("count:desc, id:asc"));
        assert_eq!(
            items(&slots),
            vec![
                (Some("minecraft:dirt"), 64),
                (Some("minecraft:stone"), 8),
                (Some("minecraft:apple"), 2),
            ]
        );
        sort_slots_with_rules(&mut slots, &rules("id:desc"));
        assert_eq!(
            items(&slots),
            vec![
                (Some("minecraft:stone"), 8),
                (Some("minecraft:dirt"), 64),
                (Some("minecraft:apple"), 2),
            ]
        );
    }

    #[test]
    fn tag_rule_sorts_by_membership() {
        let mut slots = vec![
            slot(0, Some("minecraft:apple"), 1),
            slot(1, Some("minecraft:oak_planks"), 1),
        ];
        slots[0]
            .facts
            .tags
            .push(("minecraft:planks".to_owned(), Some(false)));
        slots[1]
            .facts
            .tags
            .push(("minecraft:planks".to_owned(), Some(true)));
        sort_slots_with_rules(&mut slots, &rules("tag[minecraft:planks]:desc, id:asc"));
        assert_eq!(slots[0].item.as_deref(), Some("minecraft:oak_planks"));
        assert_eq!(slots[1].item.as_deref(), Some("minecraft:apple"));
        sort_slots_with_rules(&mut slots, &rules("tag[minecraft:planks]:asc, id:asc"));
        assert_eq!(slots[0].item.as_deref(), Some("minecraft:apple"));
        assert_eq!(slots[1].item.as_deref(), Some("minecraft:oak_planks"));
    }

    #[test]
    fn enchant_rule_sorts_by_level_or_total() {
        let mut slots = vec![
            slot(0, Some("minecraft:sword"), 1),
            slot(1, Some("minecraft:pickaxe"), 1),
        ];
        slots[0]
            .facts
            .enchants
            .push(("minecraft:sharpness".to_owned(), 5));
        slots[1]
            .facts
            .enchants
            .push(("minecraft:sharpness".to_owned(), 2));
        slots[1]
            .facts
            .enchants
            .push(("minecraft:mending".to_owned(), 1));
        sort_slots_with_rules(&mut slots, &rules("enchant[minecraft:sharpness]:desc"));
        assert_eq!(slots[0].item.as_deref(), Some("minecraft:sword"));
        sort_slots_with_rules(&mut slots, &rules("enchant:asc"));
        assert_eq!(slots[0].item.as_deref(), Some("minecraft:pickaxe"));
    }

    #[test]
    fn nbt_rule_sorts_by_component_text() {
        let mut slots = vec![
            slot(0, Some("minecraft:sword"), 1),
            slot(1, Some("minecraft:pickaxe"), 1),
        ];
        slots[0].facts.nbt = "{damage:i3}".to_owned();
        slots[0]
            .facts
            .nbt_components
            .push(("minecraft:damage".to_owned(), "i3".to_owned()));
        slots[1].facts.nbt = "{damage:i1}".to_owned();
        slots[1]
            .facts
            .nbt_components
            .push(("minecraft:damage".to_owned(), "i1".to_owned()));
        sort_slots_with_rules(&mut slots, &rules("nbt[minecraft:damage]:desc"));
        assert_eq!(slots[0].item.as_deref(), Some("minecraft:sword"));
        sort_slots_with_rules(&mut slots, &rules("nbt:asc"));
        assert_eq!(slots[0].item.as_deref(), Some("minecraft:pickaxe"));
    }
}
