//! Limit on how much book text one player can carry: books stacked inside shulker boxes and
//! bundles make the saved player data grow without bound.
//!
//! With a limit set, a shulker box stops taking books or bundles past that many bytes, and a
//! bundle takes no book at all. Zero keeps vanilla behaviour; the server configuration sets
//! 102400 by default.

use std::cell::{Cell, RefCell};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use pumpkin_nbt::tag::NbtTag;
use pumpkin_util::text::{TextComponent, TextContent, style::Style};

use crate::data_component_impl::{
    BundleContentsImpl, DataComponentImpl, WritableBookContentImpl, WrittenBookContentImpl,
};
use crate::item_stack::ItemStack;

/// Bytes a shulker box may hold, set once from the server configuration.
pub static LIMIT: AtomicUsize = AtomicUsize::new(0);

/// What the box itself and the slot numbers add around the items once saved.
const BOX_OVERHEAD: usize = 2048;

thread_local! {
    static REFUSED: Cell<bool> = const { Cell::new(false) };
    /// The last incoming item weighed: one attempt asks every slot of a box about the same item.
    static INCOMING: RefCell<Option<(ItemStack, usize)>> = const { RefCell::new(None) };
}

fn incoming_weight(stack: &ItemStack) -> usize {
    INCOMING.with_borrow_mut(|last| match last {
        Some((item, weight)) if item.are_items_and_components_equal(stack) => *weight,
        _ => {
            let weight = weight(stack);
            *last = Some((stack.clone(), weight));
            weight
        }
    })
}

/// Whether something was refused on this thread since the last call.
#[must_use]
pub fn take_refused() -> bool {
    REFUSED.replace(false)
}

/// Puts back what [`take_refused`] took, for a caller further up.
pub fn mark_refused() {
    REFUSED.set(true);
}

/// A written or writable book, or a bundle holding one.
#[must_use]
pub fn holds_book(stack: &ItemStack) -> bool {
    stack
        .get_data_component::<WrittenBookContentImpl>()
        .is_some()
        || stack
            .get_data_component::<WritableBookContentImpl>()
            .is_some()
        || stack
            .get_data_component::<BundleContentsImpl>()
            .is_some_and(|bundle| bundle.items.iter().any(holds_book))
}

/// Bytes of a string once saved as JSON text.
#[must_use]
pub fn text_weight(text: &str) -> usize {
    // Byte by byte: everything escaped is ASCII, and this runs on whole books every tick.
    text.bytes()
        .map(|b| match b {
            b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 8 | 12 => 2,
            0..=0x1f => 6,
            _ => 1,
        })
        .sum()
}

/// An upper bound of the bytes a tag takes in the saved player, where every tag is listed as
/// `["x",value]` and compounds and lists point at their children by index.
fn tag_weight(tag: &NbtTag) -> usize {
    8 + match tag {
        NbtTag::End
        | NbtTag::Byte(_)
        | NbtTag::Short(_)
        | NbtTag::Int(_)
        | NbtTag::Long(_)
        | NbtTag::Float(_)
        | NbtTag::Double(_) => 20,
        NbtTag::String(text) => text_weight(text) + 2,
        NbtTag::ByteArray(values) => values.len() * 5,
        NbtTag::IntArray(values) => values.len() * 12,
        NbtTag::LongArray(values) => values.len() * 21,
        NbtTag::List(values) => values.iter().map(|v| tag_weight(v) + 8).sum(),
        NbtTag::Compound(values) => values
            .child_tags
            .iter()
            .map(|(key, v)| text_weight(key) + 14 + tag_weight(v))
            .sum(),
    }
}

/// A compound entry: its key, the index pointing at the value and the value.
fn entry(key: &str, value: usize) -> usize {
    text_weight(key) + 14 + value
}

/// What one more page adds, besides its text, to the weight of the pages of a book. Taken from
/// the very function that writes the book, so the two cannot drift apart.
fn page_overhead(one: &NbtTag, none: &NbtTag) -> usize {
    tag_weight(one) - tag_weight(none)
}

fn writable_weight(book: &WritableBookContentImpl) -> usize {
    static SIZES: LazyLock<(usize, usize)> = LazyLock::new(|| {
        let with = |pages| WritableBookContentImpl { pages }.write_data();
        let none = with(Vec::new());
        (
            tag_weight(&none),
            page_overhead(&with(vec![String::new()]), &none),
        )
    });
    let (empty, page) = *SIZES;
    empty
        + book
            .pages
            .iter()
            .map(|p| page + text_weight(p))
            .sum::<usize>()
}

/// The text of a component with no style and no children, which is what most pages are.
fn plain_text(component: &TextComponent) -> Option<&str> {
    match component.0.content.as_ref() {
        TextContent::Text { text }
            if component.0.extra.is_empty() && *component.0.style == Style::default() =>
        {
            Some(text)
        }
        _ => None,
    }
}

fn written_weight(book: &WrittenBookContentImpl) -> usize {
    let with = |pages| {
        WrittenBookContentImpl {
            title: book.title.clone(),
            author: book.author.clone(),
            generation: book.generation,
            pages,
            resolved: book.resolved,
        }
        .write_data()
    };
    static PLAIN_PAGE: LazyLock<usize> = LazyLock::new(|| {
        let with = |pages| {
            WrittenBookContentImpl {
                title: String::new(),
                author: String::new(),
                generation: 0,
                pages,
                resolved: false,
            }
            .write_data()
        };
        page_overhead(&with(vec![TextComponent::text("")]), &with(Vec::new()))
    });
    let none = with(Vec::new());
    let pages: usize = book
        .pages
        .iter()
        .map(|page| match plain_text(page) {
            Some(text) => *PLAIN_PAGE + text_weight(text),
            // Styled: written out, only this page.
            None => page_overhead(&with(vec![page.clone()]), &none),
        })
        .sum();
    tag_weight(&none) + pages
}

fn component_weight(data: &dyn DataComponentImpl) -> usize {
    let any = data.as_any();
    if let Some(book) = any.downcast_ref::<WritableBookContentImpl>() {
        writable_weight(book)
    } else if let Some(book) = any.downcast_ref::<WrittenBookContentImpl>() {
        written_weight(book)
    } else {
        tag_weight(&data.write_data())
    }
}

/// An upper bound of the bytes an item takes in the saved player.
///
/// The same total as weighing `to_nbt`, without building it: book pages are only measured.
#[must_use]
pub fn weight(stack: &ItemStack) -> usize {
    if stack.is_empty() {
        return 0;
    }
    let components: usize = stack
        .patch
        .iter()
        .filter(|(id, _)| id.is_persistent())
        .map(|(id, data)| match data {
            Some(data) => entry(id.to_name(), component_weight(data.as_ref())),
            // A removed component is written as an empty compound.
            None => entry(&format!("!{}", id.to_name()), 8),
        })
        .sum();
    let id = 8 + "minecraft:".len() + stack.item.registry_key.len() + 2;
    8 + entry("id", id) + entry("count", 8 + 20) + entry("components", 8 + components)
}

/// Never more than [`weight`]: only the length of each page, without reading it. Enough to
/// refuse a book into a box that has no room for it at almost no cost.
#[must_use]
pub fn weight_floor(stack: &ItemStack) -> usize {
    let writable = stack
        .get_data_component::<WritableBookContentImpl>()
        .map_or(0, |book| book.pages.iter().map(String::len).sum());
    let written = stack
        .get_data_component::<WrittenBookContentImpl>()
        .map_or(0, |book| {
            book.pages.iter().filter_map(plain_text).map(str::len).sum()
        });
    let bundled = stack
        .get_data_component::<BundleContentsImpl>()
        .map_or(0, |bundle| bundle.items.iter().map(weight_floor).sum());
    writable + written + bundled
}

/// The weight of a slot of a box, weighed once: `cached` is zero until then, and whoever
/// changes the slot must set it back to zero.
fn slot_weight(stack: &ItemStack, cached: &AtomicUsize) -> usize {
    if stack.is_empty() {
        return 0;
    }
    let known = cached.load(Ordering::Relaxed);
    if known != 0 {
        return known;
    }
    let weight = weight(stack);
    cached.store(weight, Ordering::Relaxed);
    weight
}

/// Whether `incoming` may go into `slot` of a box holding `items`, with one cached weight per
/// slot in `weights`.
///
/// The slot's own content is not counted, as it is replaced, and what is already there is
/// always accepted: slots ask this before letting part of a stack be taken.
#[must_use]
pub fn fits(
    items: &[ItemStack],
    weights: &[AtomicUsize],
    slot: usize,
    incoming: &ItemStack,
    limit: usize,
) -> bool {
    if items
        .get(slot)
        .is_some_and(|current| current.are_items_and_components_equal(incoming))
    {
        return true;
    }
    let others: usize = items
        .iter()
        .zip(weights)
        .enumerate()
        .filter(|(i, _)| *i != slot)
        .map(|(_, (stack, cached))| slot_weight(stack, cached))
        .sum();
    // Most refusals end at the floor, without weighing what comes in.
    let taken = others + BOX_OVERHEAD;
    let fits = taken + weight_floor(incoming) < limit && taken + incoming_weight(incoming) <= limit;
    if !fits {
        REFUSED.set(true);
    }
    fits
}

/// Whether a shulker box rule applies to this item at all, so other items cost nothing.
#[must_use]
pub fn limit_for(stack: &ItemStack) -> Option<usize> {
    let limit = LIMIT.load(Ordering::Relaxed);
    (limit > 0
        && (holds_book(stack)
            || stack
                .get_data_component::<BundleContentsImpl>()
                .is_some_and(|bundle| !bundle.items.is_empty())))
    .then_some(limit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item::Item;

    #[test]
    fn a_control_character_weighs_six_bytes_as_saved() {
        assert_eq!(text_weight("a\u{1}\"\n"), 1 + 6 + 2 + 2);
        assert_eq!(text_weight("é한"), 2 + 3);
    }

    /// Bytes of the saved form: every tag listed as `["x",value]`, children by index.
    fn saved_bytes(tag: &NbtTag, tags: &mut Vec<String>) -> usize {
        let value = match tag {
            NbtTag::Byte(v) => v.to_string(),
            NbtTag::Int(v) => v.to_string(),
            NbtTag::String(v) => serde_json::Value::from(v.as_ref()).to_string(),
            NbtTag::List(values) => {
                let ids: Vec<usize> = values.iter().map(|v| saved_bytes(v, tags)).collect();
                format!("{ids:?}")
            }
            NbtTag::Compound(values) => {
                let entries: Vec<String> = values
                    .child_tags
                    .iter()
                    .map(|(key, v)| {
                        let id = saved_bytes(v, tags);
                        format!("[{},{id}]", serde_json::Value::from(key.as_ref()))
                    })
                    .collect();
                format!("[{}]", entries.join(","))
            }
            other => panic!("not in these items: {other:?}"),
        };
        tags.push(format!("[\"x\",{value}]"));
        tags.len() - 1
    }

    #[test]
    fn the_weight_is_never_below_the_saved_form() {
        for (pages, page) in [(100, "a"), (100, "\u{1}\"\\\né한"), (1, "")] {
            let mut book = ItemStack::new(1, &Item::WRITABLE_BOOK);
            book.set_data_component(WritableBookContentImpl {
                pages: vec![page.repeat(200); pages],
            });
            let mut tags = Vec::new();
            saved_bytes(&NbtTag::Compound(book.to_nbt().unwrap()), &mut tags);
            let saved = format!("[0,[{}]]", tags.join(",")).len();
            assert!(weight(&book) >= saved, "{} < {saved}", weight(&book));
        }
    }

    #[test]
    fn the_direct_weight_is_the_weight_of_what_is_written() {
        use crate::data_component_impl::{CustomNameImpl, LoreImpl};

        let text = "a\u{1}\"\\\n\té한 ".repeat(100);
        let written = |pages: Vec<TextComponent>| {
            let mut stack = ItemStack::new(3, &Item::WRITTEN_BOOK);
            stack.set_data_component(WrittenBookContentImpl {
                title: "título \"x\"".to_owned(),
                author: "autor".to_owned(),
                generation: 2,
                pages,
                resolved: true,
            });
            stack
        };
        let mut writable = ItemStack::new(1, &Item::WRITABLE_BOOK);
        writable.set_data_component(WritableBookContentImpl {
            pages: vec![text.clone(), String::new(), "x".to_owned()],
        });
        let mut blank = ItemStack::new(1, &Item::WRITABLE_BOOK);
        blank.set_data_component(WritableBookContentImpl { pages: Vec::new() });
        let mut named = writable.clone();
        named.set_data_component(CustomNameImpl {
            name: TextComponent::text("nome"),
        });
        named.set_data_component(LoreImpl {
            lines: vec![TextComponent::text(text.clone())],
        });
        named
            .patch
            .push((crate::data_component::DataComponent::Damage, None));
        let mut bundle = ItemStack::new(1, &Item::BUNDLE);
        bundle.set_data_component(BundleContentsImpl::new(vec![named.clone()]));

        for stack in [
            ItemStack::new(64, &Item::DIAMOND),
            writable,
            blank,
            written(vec![
                TextComponent::text(text.clone()),
                TextComponent::text(""),
            ]),
            written(vec![
                TextComponent::text(text.clone()).bold(),
                TextComponent::text("a").add_child(TextComponent::text("b")),
            ]),
            written(Vec::new()),
            named,
            bundle,
        ] {
            let built = tag_weight(&NbtTag::Compound(stack.to_nbt().unwrap()));
            assert!(weight_floor(&stack) <= weight(&stack));
            assert_eq!(weight(&stack), built, "{}", stack.item.registry_key);
        }
    }

    #[test]
    fn a_bundle_that_holds_a_book_only_gives_back() {
        LIMIT.store(100 * 1024, Ordering::Relaxed);
        let mut book = ItemStack::new(1, &Item::WRITABLE_BOOK);
        book.set_data_component(WritableBookContentImpl { pages: Vec::new() });
        let mut old = BundleContentsImpl::new(vec![book.clone()]);
        let mut empty = BundleContentsImpl::EMPTY;

        assert!(!empty.try_insert(&mut book));
        assert!(!old.try_insert(&mut ItemStack::new(1, &Item::DIAMOND)));
        assert_eq!(book.item_count, 1);
        assert!(old.try_extract().is_some());
    }
}
