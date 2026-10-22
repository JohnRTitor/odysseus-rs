//! The model picker, and the favourites set it shares with the models list.
//!
//! **Why this module exists.** The Python keeps the user's favourite models in
//! browser storage, and *two* pieces of JavaScript read and write that storage:
//! the chatbox model picker (`static/js/modelPicker.js:17`) and the sidebar
//! models list (`static/js/models.js:23`). Each of them spells the storage key
//! out in full, in its own file.
//!
//! Two literals that happen to agree today are two literals that can drift. A
//! rename in one file empties the favourites in the other view, and **nothing
//! fails**: the favourite is simply gone from half the UI, with no error in the
//! console and no status code to notice. So the key has exactly **one**
//! definition here — [`FAVOURITES_STORAGE_KEY`] — and both the picker and the
//! models list read it from this module when they are built.
//!
//! The same argument applies to the *format* of the stored value. The Python
//! stores `JSON.stringify(list)`, a JSON array of model ids, and reads it back
//! with `JSON.parse`. An encoder that wrote an object and a decoder that read
//! an array would drift just as silently as the key, so the format is written
//! down once as well: [`favourites_to_json`] and [`favourites_from_json`].
//!
//! **The operations are pure functions over a model list**, not functions that
//! reach for `localStorage`. The set arithmetic is the part that has to be
//! right, and a test that needs a browser to check a set operation is a test
//! nobody runs. The browser accessor is deliberately absent: the picker is
//! rendered disabled (see [`ModelPicker`]), and when it is enabled it will read
//! and write through these two functions and this one key.

use {
    leptos::prelude::*,
    serde_json::Value,
    std::{
        collections::{HashMap, HashSet},
        fmt,
    },
};

/// The browser-storage key the favourites live under.
///
/// **Exactly one definition, on purpose.** The Python writes the same key in
/// two files — `static/js/modelPicker.js:17` and `static/js/models.js:23` — and
/// the comment above the first one says why they have to agree:
///
/// > Favorites is the SAME key the sidebar Models section uses, so a favorite
/// > toggled here shows up there and vice-versa.
///
/// In Rust that agreement is structural rather than editorial: both callers
/// name this constant, so there is no second literal to drift. The literal
/// itself is pinned by a test, because a rename here is exactly as silent as a
/// rename there — the favourites would still load, just from a different key,
/// and the user's would appear to have vanished.
///
/// That test is a **crate-wide scan** in `crates/ui/tests/model_picker.rs`: it
/// reads every file under `src/` — not a hand-written list of them, so the
/// models list cannot arrive with a second copy of the key — and asserts that
/// the literal appears in the code of exactly one file, exactly once in it.
///
/// The value is the Python's, unchanged, so a browser that has been using
/// Odysseus keeps its favourites across the port.
pub const FAVOURITES_STORAGE_KEY: &str = "odysseus-model-favorites";

/// What the models page will eventually hold.
///
/// Named so the string is greppable from both the Rust and the rendered HTML,
/// as `app::NOT_BUILT_SETTINGS` is.
pub const NOT_BUILT_MODELS: &str =
    "A searchable list of every model offered by the configured providers.";

/// Why the picker is disabled, in the words the user reads.
///
/// `AGENTS.md` N2: an incomplete feature says so. The models list has no data
/// source in the Rust port yet, so the picker cannot offer a model to pick or
/// to favourite, and it says that rather than rendering an empty dropdown.
pub const MODEL_PICKER_DISABLED_REASON: &str =
    "The models list is not built yet, so no model can be picked or favourited.";

/// A model's identifier, as the provider reports it.
///
/// A newtype rather than a bare `String` so that a model id cannot be confused
/// with a display name, or with the endpoint the model came from.
///
/// The id is a `Box<str>` rather than a `String` (`AGENTS.md` §12.1, rule 1):
/// an id is never mutated, and a `String` carries a capacity field that means
/// nothing once the id is stored — 24 bytes against the 16 a `Box<str>` costs.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ModelId(Box<str>);

impl ModelId {
    /// The id, as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for ModelId {
    fn from(value: String) -> Self {
        Self(value.into_boxed_str())
    }
}

impl From<&str> for ModelId {
    fn from(value: &str) -> Self {
        Self(value.into())
    }
}

impl fmt::Display for ModelId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One model a provider offers: its id, and the name to show for it.
///
/// The Python carries more per model — the endpoint URL, the endpoint name, an
/// offline flag, a model type — but none of that is needed to decide *which
/// models are favourites*, and the models list does not exist in the Rust port
/// yet, so a row is kept to what the picker renders.
///
/// Both fields are `Box<str>` rather than `String` (`AGENTS.md` §12.1, rule 1):
/// neither is ever mutated, and the capacity field a `String` carries means
/// nothing once the row is stored. Together they take the row from 48 bytes to
/// 32.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelEntry {
    id: ModelId,
    display: Box<str>,
}

impl ModelEntry {
    /// A model with the given id and display name.
    #[must_use]
    pub fn new(id: impl Into<ModelId>, display: impl Into<Box<str>>) -> Self {
        Self {
            id: id.into(),
            display: display.into(),
        }
    }

    /// The model's id — the value the favourites set stores.
    #[must_use]
    pub fn id(&self) -> &ModelId {
        &self.id
    }

    /// The name to show for this model.
    #[must_use]
    pub fn display(&self) -> &str {
        &self.display
    }
}

/// The set of favourited models, in the order they were favourited.
///
/// **Insertion-ordered, like the Python.** `modelPicker.js` stores the
/// favourites as an array and renders its "Favorites" section in that order,
/// and `models.js` sorts its favourites section by `favs.indexOf(m.mid)` — by
/// favourited order — unless the user has chosen another sort mode. A set that
/// reordered them would silently change which favourite comes first.
///
/// Uniqueness is an invariant: a model is either a favourite or it is not.
/// [`Favourites::add`] on a model that is already a favourite changes nothing,
/// which is what the Python's `includes` check amounts to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Favourites {
    ids: Vec<ModelId>,
}

impl Favourites {
    /// An empty set of favourites.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Build a set from ids, keeping the first occurrence of each.
    ///
    /// The Python's stored array can hold the same id twice — nothing
    /// deduplicates it — but `includes` ignores the duplicate, so the duplicate
    /// is dropped here too rather than counted twice.
    #[must_use]
    pub fn from_ids<I>(ids: I) -> Self
    where
        I: IntoIterator<Item = ModelId>,
    {
        let mut favourites = Self::default();
        for id in ids {
            favourites.add(id);
        }
        favourites
    }

    /// Favourite a model.
    ///
    /// Returns `true` if the model was not a favourite before, so the caller
    /// can tell a change from a no-op.
    pub fn add(&mut self, id: ModelId) -> bool {
        if self.contains(&id) {
            return false;
        }
        self.ids.push(id);
        true
    }

    /// Un-favourite a model.
    ///
    /// Returns `true` if the model was a favourite.
    pub fn remove(&mut self, id: &ModelId) -> bool {
        let Some(index) = self.ids.iter().position(|candidate| candidate == id) else {
            return false;
        };
        self.ids.remove(index);
        true
    }

    /// Favourite a model if it is not one, un-favourite it if it is.
    ///
    /// Returns `true` when the model **is** a favourite afterwards, which is
    /// what the Python's `_toggleFavorite` returns (`i < 0`).
    pub fn toggle(&mut self, id: ModelId) -> bool {
        if self.remove(&id) {
            return false;
        }
        self.add(id);
        true
    }

    /// Whether the model is a favourite.
    #[must_use]
    pub fn contains(&self, id: &ModelId) -> bool {
        self.ids.contains(id)
    }

    /// The favourite ids, in the order they were favourited.
    #[must_use]
    pub fn ids(&self) -> &[ModelId] {
        &self.ids
    }

    /// Take the set apart, yielding its ids in favourited order.
    ///
    /// Consuming, because a caller that only needs the ids should not have to
    /// keep the set alive to read them.
    #[must_use]
    pub fn into_ids(self) -> Vec<ModelId> {
        self.ids
    }

    /// How many models are favourited.
    #[must_use]
    pub fn len(&self) -> usize {
        self.ids.len()
    }

    /// Whether there are no favourites at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    /// The favourited models, resolved against `models`.
    ///
    /// A favourite whose model is no longer offered is **dropped**: the Python
    /// drops it too — `favs.map(...).filter(Boolean)` in `modelPicker.js`, and
    /// `if (favModels.length > 0)` in `models.js` — so a favourite for a model
    /// that was removed does not render as an empty row and is not counted.
    ///
    /// The order is the favourites' own order, not the list's.
    ///
    /// The resolution costs **O(models + favourites)**, not
    /// O(models × favourites): the list is indexed by id once and each
    /// favourite is then a single lookup. With 500 models and 50 favourites
    /// that is the difference between 25,000 string comparisons and 550 — and
    /// the models list is exactly the case where the list is long.
    #[must_use]
    pub fn models<'a>(&self, models: &'a [ModelEntry]) -> Vec<&'a ModelEntry> {
        let index = ModelIndex::new(models);
        self.ids.iter().filter_map(|id| index.get(id)).collect()
    }
}

/// A models list, indexed by id.
///
/// Built once and then queried, because the picker asks two questions about
/// the same list — "which model is this favourite?" and "is this model a
/// favourite?" — and answering either with a linear scan of the other side is
/// O(favourites × models) string comparisons. The map answers both in one
/// step, so a render costs O(models + favourites).
#[derive(Debug)]
struct ModelIndex<'a> {
    by_id: HashMap<&'a ModelId, &'a ModelEntry>,
}

impl<'a> ModelIndex<'a> {
    /// Index a models list by id.
    ///
    /// The **first** model with an id wins, as `models.find(…)` did: the
    /// Python resolves a favourite to the first model carrying that id, and a
    /// map built by insertion would keep the last one instead.
    fn new(models: &'a [ModelEntry]) -> Self {
        let mut by_id = HashMap::with_capacity(models.len());
        for model in models {
            by_id.entry(&model.id).or_insert(model);
        }
        Self { by_id }
    }

    /// The model with this id, if the list offers it.
    fn get(&self, id: &ModelId) -> Option<&'a ModelEntry> {
        self.by_id.get(id).copied()
    }
}

/// Encode the favourites the way the Python stores them.
///
/// The Python writes `JSON.stringify(list)` — a JSON array of model ids —
/// under [`FAVOURITES_STORAGE_KEY`], and the models list reads it back with
/// `JSON.parse`. The encoding is part of the shared contract between the two
/// views, so it is written down once, here.
#[must_use]
pub fn favourites_to_json(favourites: &Favourites) -> String {
    let ids: Vec<&str> = favourites.ids().iter().map(ModelId::as_str).collect();
    // Serialising a list of strings cannot fail, so this arm is unreachable.
    // It is `[]` rather than an empty string because an empty string is not
    // valid JSON and would make the *reader* fail too, whereas an empty array
    // reads as "no favourites" — the safe direction.
    serde_json::to_string(&ids).unwrap_or_else(|_| String::from("[]"))
}

/// Decode a stored favourites blob.
///
/// Mirrors the Python's `_loadList`: a blob that is not JSON, or is JSON but
/// not an array, reads as "no favourites"; an array keeps its string entries
/// and ignores anything else, which is what `Array.isArray(a) ? a : []`
/// followed by `includes(m.mid)` amounts to.
#[must_use]
pub fn favourites_from_json(raw: &str) -> Favourites {
    let Ok(entries) = serde_json::from_str::<Vec<Value>>(raw) else {
        return Favourites::default();
    };
    Favourites::from_ids(entries.iter().filter_map(Value::as_str).map(ModelId::from))
}

/// The model picker.
///
/// **Rendered disabled, with a reason** (`AGENTS.md` N2): the models list has
/// no data source in the Rust port yet, so there is nothing to pick and
/// nothing to favourite. The component takes the model list as a prop rather
/// than fetching it — the models list is not built, and a component that
/// invented models would be a plausible-looking stub.
///
/// The favourites are a prop for the same reason: the server has no browser
/// storage to read them from, and the browser half that will read them is not
/// built yet. What *is* built is the shared contract — the key, the stored
/// format and the set operations — which lives in this module and is what the
/// picker and the models list will both use.
///
/// The user-visible strings keep the Python's American spelling ("Favorites",
/// "Add to favorites") because they are copied text from the original UI; the
/// Rust identifiers use the spelling this codebase uses.
#[expect(
    clippy::must_use_candidate,
    reason = "`#[component]` expands the function and does not carry a `#[must_use]` placed before it through"
)]
#[component]
pub fn ModelPicker(
    /// The models to offer, in the order they should be listed.
    models: Vec<ModelEntry>,
    /// The models the user has favourited.
    favourites: Favourites,
) -> impl IntoView {
    // The models are indexed once, and everything that asks about a model
    // asks the index. Resolving each favourite with a linear scan of the
    // list would be O(favourites × models) string comparisons per render,
    // and the models list is exactly where the list is long.
    let index = ModelIndex::new(&models);

    // The favourite rows are resolved against the index first, and copied out,
    // so that the list itself can be consumed by the row loop below.
    //
    // A favourite for a model that is no longer offered is dropped here, which
    // is what the Python does — and it is why the count below counts only
    // favourites that can actually be shown.
    let favourite_ids = favourites.into_ids();
    let favourite_rows: Vec<(String, String)> = favourite_ids
        .iter()
        .filter_map(|id| index.get(id))
        .map(|model| (model.id().as_str().to_owned(), model.display().to_owned()))
        .collect();

    // The ids are needed as a *set* as well: the row loop below asks, for each
    // model, whether it is a favourite, and scanning the favourites per model
    // is the same quadratic problem the index above solves for the other half.
    let favourite_set: HashSet<&ModelId> = favourite_ids.iter().collect();

    view! {
        <section
            id="model-picker"
            data-testid="model-picker"
            aria-disabled="true"
            class="flex flex-col gap-3 rounded-md border border-dashed p-4"
        >
            <h2 class="text-sm font-medium" data-testid="model-picker-heading">
                "Models"
            </h2>
            <p class="text-sm opacity-60" data-testid="model-picker-not-built">
                {NOT_BUILT_MODELS}
            </p>
            <p class="text-sm opacity-60" data-testid="model-picker-disabled-reason">
                {MODEL_PICKER_DISABLED_REASON}
            </p>
            <button
                type="button"
                disabled
                data-testid="model-picker-control"
                class="w-fit cursor-not-allowed rounded border px-3 py-1 text-sm opacity-50"
            >
                "Select a model"
            </button>
            <section class="flex flex-col gap-1" data-testid="model-picker-favourites">
                <h3 class="text-sm font-medium" data-testid="model-picker-favourites-heading">
                    "Favorites"
                </h3>
                <p class="text-sm opacity-60" data-testid="model-picker-favourites-count">
                    {favourite_rows.len().to_string()}
                </p>
                <ul class="list-none" data-testid="model-picker-favourites-list">
                    {favourite_rows
                        .into_iter()
                        .map(|(id, display)| {
                            view! {
                                <li
                                    class="text-sm"
                                    data-testid="model-picker-favourite"
                                    data-model-id=id
                                >
                                    {display}
                                </li>
                            }
                        })
                        .collect_view()}
                </ul>
            </section>
            <ul class="list-none" data-testid="model-picker-models">
                {models
                    .into_iter()
                    .map(|model| {
                        let id = model.id().as_str().to_owned();
                        let display = model.display().to_owned();
                        // The Python's dot carries the state twice: `active` for
                        // the eye, and `aria-pressed` for the screen reader.
                        let (label, pressed) = if favourite_set.contains(model.id()) {
                            ("Remove from favorites", "true")
                        } else {
                            ("Add to favorites", "false")
                        };
                        view! {
                            <li
                                class="flex items-center gap-2 text-sm"
                                data-testid="model-picker-model"
                                data-model-id=id
                            >
                                <span data-testid="model-picker-model-display">
                                    {display}
                                </span>
                                <button
                                    type="button"
                                    disabled
                                    title=label
                                    aria-label=label
                                    aria-pressed=pressed
                                    data-testid="model-picker-favourite-toggle"
                                    class="cursor-not-allowed opacity-50 aria-pressed:opacity-100"
                                >
                                    "●"
                                </button>
                            </li>
                        }
                    })
                    .collect_view()}
            </ul>
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::{
        FAVOURITES_STORAGE_KEY, Favourites, ModelEntry, ModelId, favourites_from_json,
        favourites_to_json,
    };

    fn model(id: &str) -> ModelEntry {
        ModelEntry::new(id, format!("Provider/{id}"))
    }

    fn id(id: &str) -> ModelId {
        ModelId::from(id)
    }

    /// The favourites set is the in-memory form of a stored thing, so its
    /// footprint is bounded like every other one (`AGENTS.md` §11). It is a
    /// `Vec` of ids — three words on 64-bit — and the ids themselves are
    /// heap-allocated, so the set does not grow with the number of favourites.
    ///
    /// The ids and the display names are `Box<str>` (`AGENTS.md` §12.1, rule
    /// 1), which is what keeps a row at 32 bytes: as `String` each of them
    /// would carry a capacity field that means nothing once the row is stored.
    #[test]
    fn the_favourites_set_has_a_bounded_footprint() {
        assert!(
            size_of::<Favourites>() <= 32,
            "Favourites grew to {} bytes",
            size_of::<Favourites>()
        );
        assert!(
            size_of::<ModelId>() <= 16,
            "ModelId grew to {} bytes",
            size_of::<ModelId>()
        );
        assert!(
            size_of::<ModelEntry>() <= 32,
            "ModelEntry grew to {} bytes",
            size_of::<ModelEntry>()
        );
    }

    /// The key is the one the Python uses, in both of the files that use it.
    ///
    /// A rename is invisible: the picker and the models list would each keep
    /// their own favourites, the user's would be gone from one of them, and
    /// nothing would report an error. So the literal is pinned here.
    ///
    /// That this is the *only* definition is asserted by the crate-wide scan
    /// in `crates/ui/tests/model_picker.rs`, which reads every file under
    /// `src/` rather than a hand-written list of them: it has to cover the
    /// files that do not exist yet — the models list, for one — and a
    /// `#[cfg(test)]` module cannot reach the disk for them. What that scan
    /// asserts is that the literal appears in the code of exactly one file in
    /// the crate, and exactly once in it.
    #[test]
    fn the_favourites_key_is_the_one_the_python_uses() {
        assert_eq!(FAVOURITES_STORAGE_KEY, "odysseus-model-favorites");
    }

    /// The set arithmetic is the part that has to be right, and it is checked
    /// here rather than in a browser.
    #[test]
    fn adding_then_removing_a_favourite_returns_to_the_original_set() {
        let mut favourites = Favourites::from_ids([id("gpt-4o"), id("claude-3")]);
        let before = favourites.clone();

        assert!(favourites.add(id("gemini-2")));
        assert_eq!(favourites.len(), 3);
        assert!(favourites.contains(&id("gemini-2")));

        assert!(favourites.remove(&id("gemini-2")));
        assert_eq!(favourites, before);
        assert!(!favourites.contains(&id("gemini-2")));
    }

    /// Removing something that is not there is not an error, and neither is
    /// adding a favourite twice.
    #[test]
    fn adding_a_favourite_twice_changes_nothing() {
        let mut favourites = Favourites::default();
        assert!(favourites.add(id("gpt-4o")));
        assert!(!favourites.add(id("gpt-4o")));
        assert_eq!(favourites.len(), 1);
        assert!(!favourites.remove(&id("gemini-2")));
        assert_eq!(favourites.len(), 1);
    }

    /// The Python's `_toggleFavorite` returns `i < 0` — true when the model
    /// *is* a favourite afterwards. The port returns the same thing, so a
    /// caller can show "Favorited" or "Unfavorited" without checking again.
    #[test]
    fn toggling_reports_whether_the_model_is_now_a_favourite() {
        let mut favourites = Favourites::default();
        assert!(favourites.toggle(id("gpt-4o")));
        assert!(favourites.contains(&id("gpt-4o")));
        assert!(!favourites.toggle(id("gpt-4o")));
        assert!(!favourites.contains(&id("gpt-4o")));
    }

    /// The favourites keep the order they were favourited in, because both
    /// Python views render them that way.
    #[test]
    fn the_favourites_keep_the_order_they_were_added_in() {
        let mut favourites = Favourites::default();
        favourites.add(id("first"));
        favourites.add(id("second"));
        favourites.add(id("third"));
        assert_eq!(
            favourites.ids(),
            &[id("first"), id("second"), id("third")],
            "the favourites are rendered in favourited order, not sorted"
        );
    }

    /// A favourite for a model that is no longer offered is dropped: it is not
    /// rendered and it is not counted. The Python does the same — the picker
    /// filters with `filter(Boolean)` and the models list only draws the
    /// section `if (favModels.length > 0)`.
    #[test]
    fn a_favourite_that_is_not_in_the_list_is_not_rendered_or_counted() {
        let models = [model("gpt-4o"), model("claude-3")];
        let favourites = Favourites::from_ids([id("gpt-4o"), id("retired-model")]);

        let resolved = favourites.models(&models);
        assert_eq!(resolved.len(), 1, "only the offered model can be rendered");
        assert_eq!(resolved[0].id(), &id("gpt-4o"));
        assert!(
            !favourites
                .models(&models)
                .iter()
                .any(|m| m.id() == &id("retired-model")),
            "a favourite that is not offered must not render"
        );
        // The set itself still holds it — it is the *list* that dropped it, so
        // the favourite comes back if the model is offered again.
        assert!(favourites.contains(&id("retired-model")));
    }

    /// A favourite resolves to the **first** model carrying that id.
    ///
    /// The Python resolves it with `models.find(m => m.mid === fid)`, which is
    /// the first match; the same model id can be offered by two endpoints, and
    /// the two views then disagree about which one a favourite row shows. The
    /// index has to agree with the Python, which means keeping the first
    /// entry rather than the last.
    #[test]
    fn a_favourite_resolves_to_the_first_model_with_that_id() {
        let models = [
            ModelEntry::new("gpt-4o", "first/gpt-4o"),
            ModelEntry::new("gpt-4o", "second/gpt-4o"),
        ];
        let favourites = Favourites::from_ids([id("gpt-4o")]);

        let resolved = favourites.models(&models);
        assert_eq!(resolved.len(), 1, "the favourite resolves once");
        assert_eq!(
            resolved[0].display(),
            "first/gpt-4o",
            "the first model with the id wins, as the Python's `find` does"
        );
    }

    /// The resolution holds at the scale the models list will reach.
    ///
    /// 500 models and 50 favourites is the case the lookup map exists for:
    /// resolving each favourite with a linear scan of the list is 25,000
    /// string comparisons per render, against 550 for a map. The assertions
    /// are that *every* favourite resolves, in favourited order, and that a
    /// favourite for a model that is not offered is still dropped — the two
    /// things a broken map would break.
    #[test]
    fn the_favourites_resolve_at_the_scale_of_a_real_models_list() {
        let models: Vec<ModelEntry> = (0..500)
            .map(|n| ModelEntry::new(format!("model-{n}"), format!("Provider/model-{n}")))
            .collect();
        let favourites = Favourites::from_ids(
            (0..50)
                .map(|n| ModelId::from(format!("model-{n}")))
                .chain([ModelId::from("retired-model")]),
        );

        let resolved = favourites.models(&models);
        assert_eq!(
            resolved.len(),
            50,
            "every offered favourite resolves, and the retired one does not"
        );
        assert_eq!(resolved[0].id().as_str(), "model-0");
        assert_eq!(resolved[49].id().as_str(), "model-49");
    }

    /// The stored format is the Python's: a JSON array of model ids.
    #[test]
    fn the_stored_format_is_a_json_array_of_model_ids() {
        let favourites = Favourites::from_ids([id("gpt-4o"), id("claude-3")]);
        assert_eq!(favourites_to_json(&favourites), r#"["gpt-4o","claude-3"]"#);
    }

    #[test]
    fn the_stored_format_round_trips() {
        let favourites = Favourites::from_ids([id("gpt-4o"), id("claude-3")]);
        let encoded = favourites_to_json(&favourites);
        assert_eq!(favourites_from_json(&encoded), favourites);
    }

    /// Anything the Python would not read as an array reads as "no
    /// favourites" here. Failing closed matters: a corrupt blob must not
    /// silently become a *different* set of favourites.
    #[test]
    fn a_corrupt_stored_blob_reads_as_no_favourites() {
        for raw in ["", "not json", "{}", r#"{"gpt-4o":true}"#, "null"] {
            assert!(
                favourites_from_json(raw).is_empty(),
                "{raw:?} must not read as favourites"
            );
        }
    }

    /// The Python keeps the string entries of an array and ignores the rest,
    /// because `includes(m.mid)` only ever matches a string.
    #[test]
    fn a_stored_array_keeps_its_string_entries_and_ignores_the_rest() {
        let favourites = favourites_from_json(r#"["gpt-4o",7,null,"claude-3"]"#);
        assert_eq!(favourites.len(), 2);
        assert!(favourites.contains(&id("gpt-4o")));
        assert!(favourites.contains(&id("claude-3")));
    }
}
