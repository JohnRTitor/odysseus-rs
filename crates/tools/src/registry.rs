//! Tool registry and the single [`Tool`] interface.
//!
//! The registry holds declarative descriptors for all 71 native schemas plus
//! any concrete [`Tool`] implementations registered by the application. A
//! descriptor is *not* an implementation: declaring a schema never implies the
//! tool can execute. That distinction is what lets incomplete tools render as
//! unavailable rather than as fake working handlers (AGENTS.md §2, N2).
//!
//! The only way to run a tool is [`Tool::execute`], whose signature requires an
//! explicit [`SecurityContext`]. There is no default, optional, or globally
//! sourced context, so executing without one is not expressible.

use std::{collections::BTreeMap, fmt::Debug};

use crate::{
    envelope::{SecurityContext, ToolArgs, ToolError, ToolOutput},
    schemas::{FUNCTION_TOOL_SCHEMAS, ToolSchema},
};

/// Declarative metadata for one tool: its schema and its tags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolDescriptor {
    schema: &'static ToolSchema,
}

impl ToolDescriptor {
    /// Wrap a static schema in a descriptor.
    #[must_use]
    pub(crate) const fn new(schema: &'static ToolSchema) -> Self {
        Self { schema }
    }

    /// The schema the model sees.
    #[must_use]
    pub const fn schema(self) -> &'static ToolSchema {
        self.schema
    }

    /// The coarse categories attached to this tool.
    #[must_use]
    pub const fn tags(self) -> &'static [&'static str] {
        self.schema.tags
    }
}

/// The single interface every executable tool implements.
///
/// Execution takes `&SecurityContext` by reference: a caller cannot invoke a
/// tool without first constructing one explicitly. Implementations must never
/// promote their output to trusted data — see [`ToolOutput`].
pub trait Tool: Debug + Send + Sync {
    /// The schema advertised to the model.
    fn schema(&self) -> &'static ToolSchema;

    /// Tags used for registry lookup; defaults to the schema's tags.
    fn tags(&self) -> &'static [&'static str] {
        self.schema().tags
    }

    /// Execute this tool under an explicit security context.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError`] when the tool itself refuses or fails the call.
    /// Security gating happens in the execution envelope before this is called.
    fn execute(&self, args: &ToolArgs, ctx: &SecurityContext) -> Result<ToolOutput, ToolError>;
}

/// Registry of declared tool schemas and concrete implementations.
#[derive(Debug)]
pub struct ToolRegistry {
    descriptors: BTreeMap<&'static str, ToolDescriptor>,
    implementations: BTreeMap<String, Box<dyn Tool>>,
}

impl Default for ToolRegistry {
    fn default() -> Self {
        let descriptors = FUNCTION_TOOL_SCHEMAS
            .iter()
            .map(|schema| (schema.name, ToolDescriptor::new(schema)))
            .collect();
        Self {
            descriptors,
            implementations: BTreeMap::new(),
        }
    }
}

impl ToolRegistry {
    /// Look up a declared tool by its canonical name.
    #[must_use]
    pub fn descriptor(&self, name: &str) -> Option<ToolDescriptor> {
        self.descriptors.get(name).copied()
    }

    /// Look up a declared tool's schema by name.
    #[must_use]
    pub fn schema(&self, name: &str) -> Option<&'static ToolSchema> {
        self.descriptor(name).map(ToolDescriptor::schema)
    }

    /// Every declared tool carrying `tag`.
    pub fn by_tag<'a>(&'a self, tag: &'a str) -> impl Iterator<Item = ToolDescriptor> + 'a {
        self.descriptors
            .values()
            .copied()
            .filter(move |descriptor| descriptor.tags().contains(&tag))
    }

    /// Every declared tool name.
    pub fn names(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.descriptors.keys().copied()
    }

    /// Number of declared schemas.
    #[must_use]
    pub fn len(&self) -> usize {
        self.descriptors.len()
    }

    /// Whether no schemas are declared.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.descriptors.is_empty()
    }

    /// Register a concrete implementation.
    ///
    /// Registering a tool whose name is not yet declared also declares it, so
    /// the schema and the executable surface cannot drift apart. An existing
    /// implementation for the same name is replaced.
    pub fn register(&mut self, tool: Box<dyn Tool>) {
        let name = tool.schema().name;
        self.descriptors
            .entry(name)
            .or_insert_with(|| ToolDescriptor::new(tool.schema()));
        self.implementations.insert(name.to_owned(), tool);
    }

    /// The concrete implementation for `name`, if one was registered.
    #[must_use]
    pub fn implementation(&self, name: &str) -> Option<&dyn Tool> {
        self.implementations.get(name).map(Box::as_ref)
    }

    /// Whether `name` has a concrete implementation.
    #[must_use]
    pub fn is_implemented(&self, name: &str) -> bool {
        self.implementations.contains_key(name)
    }
}

#[cfg(test)]
mod tests {
    use {super::*, crate::schemas::ToolBlock};

    #[derive(Debug)]
    struct EchoTool;

    impl Tool for EchoTool {
        fn schema(&self) -> &'static ToolSchema {
            FUNCTION_TOOL_SCHEMAS
                .iter()
                .find(|schema| schema.name == "get_workspace")
                .expect("get_workspace schema exists")
        }

        fn execute(
            &self,
            args: &ToolArgs,
            _ctx: &SecurityContext,
        ) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::success(
                "get_workspace".to_owned(),
                args.content.clone(),
            ))
        }
    }

    #[test]
    fn registry_declares_all_native_schemas() {
        let registry = ToolRegistry::default();
        assert_eq!(registry.len(), 71);
        assert!(!registry.is_empty());
        assert_eq!(registry.names().count(), 71);
        let bash = registry.schema("bash").expect("bash is declared");
        assert_eq!(bash.required, &["command"]);
        assert!(registry.descriptor("does_not_exist").is_none());
    }

    #[test]
    fn registry_lookup_by_tag_is_source_derived() {
        let registry = ToolRegistry::default();
        let web: Vec<_> = registry.by_tag("web").map(|d| d.schema().name).collect();
        assert_eq!(web, ["search_hf_models", "web_fetch", "web_search"]);
        assert_eq!(registry.by_tag("no_such_tag").count(), 0);
        assert_eq!(registry.by_tag("native").count(), 71);
    }

    #[test]
    fn registering_an_implementation_exposes_it_without_losing_the_schema() {
        let mut registry = ToolRegistry::default();
        assert!(!registry.is_implemented("get_workspace"));
        registry.register(Box::new(EchoTool));
        assert!(registry.is_implemented("get_workspace"));
        assert!(registry.implementation("get_workspace").is_some());
        assert!(registry.implementation("bash").is_none());
        assert_eq!(registry.len(), 71);
    }

    #[test]
    fn tool_block_content_is_the_argument_payload() {
        let block = ToolBlock::new("bash", "ls -la");
        assert_eq!(block.tool_type, "bash");
        assert_eq!(block.content, "ls -la");
    }
}
