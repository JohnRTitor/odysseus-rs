//! Static tool schemas and native function-call conversion.
//!
//! Ported from `src/tool_schemas.py` (schema table, `function_call_to_tool_block`,
//! `_repair_document_function_args`, `_decode_loose_json_string`) with the
//! alias map from `src/tool_parsing.py` and the tool-type tags from
//! `src/agent_tools/__init__.py`. The data below is generated from those Python
//! sources; no Python runtime is needed here.
//!
//! This crate deliberately has no `serde_json` dependency, so a small,
//! self-contained JSON reader/writer lives in [`json`]. It implements exactly
//! the slice of JSON the converter needs and matches Python's `json.dumps`
//! spacing/`ensure_ascii` behaviour.

// @generated from src/tool_schemas.py — do not edit by hand.
// Source of truth: Python src/tool_schemas.py (FUNCTION_TOOL_SCHEMAS).

/// One OpenAI-compatible function tool schema, held as static data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolSchema {
    /// The canonical native tool name.
    pub name: &'static str,
    /// The description shown to the model.
    pub description: &'static str,
    /// The JSON-schema parameters object, serialised compactly.
    pub parameters_json: &'static str,
    /// Names listed in the schema's `required` array.
    pub required: &'static [&'static str],
    /// Coarse categories used by registry tag lookup.
    pub tags: &'static [&'static str],
}

/// All native function tool schemas (ported 1:1 from Python).
pub static FUNCTION_TOOL_SCHEMAS: &[ToolSchema] = &[
    ToolSchema {
        name: "bash",
        description: "Run a shell command (full access). Prefer a dedicated tool whenever one fits the job (reading, writing, editing, searching, or listing files); use bash only for what no dedicated tool covers (installs, git, builds, running programs, system info). Do NOT create or edit files via bash redirects/heredocs/sed -- use the dedicated file tools.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"command\":{\"type\":\"string\",\"description\":\"The shell command to execute\"}},\"required\":[\"command\"]}",
        required: &["command"],
        tags: &["native", "filesystem"],
    },
    ToolSchema {
        name: "python",
        description: "Execute Python code to compute a result or test something. Prefer a dedicated tool whenever one fits the job (reading, writing, or searching files); use python only for computation, data processing, or scripting no dedicated tool covers.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"code\":{\"type\":\"string\",\"description\":\"Python code to execute\"}},\"required\":[\"code\"]}",
        required: &["code"],
        tags: &["native", "filesystem"],
    },
    ToolSchema {
        name: "web_search",
        description: "Quick single web lookup for a fact or current event mid-task. NOT for 'research X' / 'do research on X' \u{2014} those are deep-research jobs; use trigger_research instead.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"query\":{\"type\":\"string\",\"description\":\"Search query\"},\"time_filter\":{\"type\":\"string\",\"enum\":[\"day\",\"week\",\"month\",\"year\"],\"description\":\"Optional freshness filter for news/latest/today queries\"}},\"required\":[\"query\"]}",
        required: &["query"],
        tags: &["native", "web"],
    },
    ToolSchema {
        name: "web_fetch",
        description: "Fetch and read the text content of a specific URL the user names (e.g. 'check example.com', 'what's on this page <url>'). Use when you already have a concrete URL/domain. NOT for open-ended searches (use web_search) or 'research X' jobs (use trigger_research). Downloads are size-budgeted; a '[partial content: ...]' notice in the result means the body was cut short and you can re-call with full=true for the rest.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"url\":{\"type\":\"string\",\"description\":\"The URL or domain to fetch (http/https; a bare domain like example.com is fine)\"},\"full\":{\"type\":\"boolean\",\"description\":\"Raise the download budget to the hard cap for large pages/files. Use only after a result reported partial content.\"}},\"required\":[\"url\"]}",
        required: &["url"],
        tags: &["native", "web"],
    },
    ToolSchema {
        name: "read_file",
        description: "Read a file from disk. Optionally read a line range with offset/limit for large files.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"path\":{\"type\":\"string\",\"description\":\"File path to read\"},\"offset\":{\"type\":\"integer\",\"description\":\"1-based line to start reading from (optional)\"},\"limit\":{\"type\":\"integer\",\"description\":\"Max number of lines to read from offset (optional)\"}},\"required\":[\"path\"]}",
        required: &["path"],
        tags: &["native", "filesystem"],
    },
    ToolSchema {
        name: "grep",
        description: "Search file contents for a regular expression across a directory tree (uses ripgrep when available, respecting .gitignore). Returns file:line:match. PREFER this over `bash grep/rg` for code search \u{2014} confined to the allowed roots, structured output.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"pattern\":{\"type\":\"string\",\"description\":\"Regular expression to search for\"},\"path\":{\"type\":\"string\",\"description\":\"Directory or file to search (optional; defaults to the project root)\"},\"glob\":{\"type\":\"string\",\"description\":\"Only search files matching this glob, e.g. '*.py' (optional)\"},\"ignore_case\":{\"type\":\"boolean\",\"description\":\"Case-insensitive match (optional)\"},\"max_results\":{\"type\":\"integer\",\"description\":\"Max matches to return (optional)\"}},\"required\":[\"pattern\"]}",
        required: &["pattern"],
        tags: &["native", "filesystem"],
    },
    ToolSchema {
        name: "glob",
        description: "Find files by glob pattern (recursive), newest first. e.g. '**/*.py'. PREFER this over `bash find/ls` for locating files \u{2014} confined to the allowed roots.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"pattern\":{\"type\":\"string\",\"description\":\"Glob pattern, e.g. '**/*.ts' or 'src/**/test_*.py'\"},\"path\":{\"type\":\"string\",\"description\":\"Base directory (optional; defaults to the project root)\"}},\"required\":[\"pattern\"]}",
        required: &["pattern"],
        tags: &["native", "filesystem"],
    },
    ToolSchema {
        name: "ls",
        description: "List the entries of a directory (folders first, then files with sizes). PREFER this over `bash ls` \u{2014} confined to the allowed roots.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"path\":{\"type\":\"string\",\"description\":\"Directory to list (optional; defaults to the project root)\"}},\"required\":[]}",
        required: &[],
        tags: &["native", "filesystem"],
    },
    ToolSchema {
        name: "get_workspace",
        description: "Return the absolute path of the active workspace folder the user is working in. File tools are confined to it; the shell starts there but is not sandboxed. Call this first when the user refers to 'the project'/'the code'/'this folder' without a path, instead of asking them. Takes no arguments.",
        parameters_json: "{\"type\":\"object\",\"properties\":{},\"required\":[]}",
        required: &[],
        tags: &["native", "filesystem"],
    },
    ToolSchema {
        name: "write_file",
        description: "Write/save a file to disk",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"path\":{\"type\":\"string\",\"description\":\"File path to write to\"},\"content\":{\"type\":\"string\",\"description\":\"File content to write\"}},\"required\":[\"path\",\"content\"]}",
        required: &["path", "content"],
        tags: &["native", "filesystem"],
    },
    ToolSchema {
        name: "edit_file",
        description: "Edit a file ON DISK by exact string replacement (home folder, project files, any real path like ~/sweden.txt or /path/to/file). This is the right tool for files on disk \u{2014} NOT edit_document (that's for editor-panel documents). PREFER this over bash (sed/echo) \u{2014} it shows a diff. old_string must match the file exactly and be unique (or set replace_all). Use write_file to create a new file.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"path\":{\"type\":\"string\",\"description\":\"File path to edit\"},\"old_string\":{\"type\":\"string\",\"description\":\"Exact text to replace (must match the file, including indentation)\"},\"new_string\":{\"type\":\"string\",\"description\":\"Replacement text\"},\"replace_all\":{\"type\":\"boolean\",\"description\":\"Replace all occurrences instead of requiring a unique match\"}},\"required\":[\"path\",\"old_string\",\"new_string\"]}",
        required: &["path", "old_string", "new_string"],
        tags: &["native", "filesystem"],
    },
    ToolSchema {
        name: "apply_patch",
        description: "Apply a multi-file source-code patch to disk. Use for real project files in the workspace when several edits belong together. Patch must use *** Begin Patch / *** End Patch with Add File, Update File, or Delete File sections. Prefer this over bash redirects/heredocs/sed.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"patch_text\":{\"type\":\"string\",\"description\":\"Patch text beginning with *** Begin Patch and ending with *** End Patch\"}},\"required\":[\"patch_text\"]}",
        required: &["patch_text"],
        tags: &["native", "filesystem"],
    },
    ToolSchema {
        name: "todowrite",
        description: "Create and maintain a structured task list for the current coding session. Use during multi-step implementation/debug/refactor work and keep statuses current.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"todos\":{\"type\":\"array\",\"description\":\"Current task list. Only one item should be in_progress.\",\"items\":{\"type\":\"object\",\"properties\":{\"content\":{\"type\":\"string\",\"description\":\"Task description\"},\"status\":{\"type\":\"string\",\"enum\":[\"pending\",\"in_progress\",\"completed\"]},\"priority\":{\"type\":\"string\",\"enum\":[\"low\",\"medium\",\"high\"]}},\"required\":[\"content\",\"status\"]}}},\"required\":[\"todos\"]}",
        required: &["todos"],
        tags: &["native", "control"],
    },
    ToolSchema {
        name: "create_document",
        description: "Create a new document in the editor panel. Use this when the user asks to write, create, build, make, or generate code, scripts, programs, games, apps, or any long-form or structured content that is more than a short paragraph, AND there is no already-open document/email draft that the request refers to. If an email compose draft is open, edit that draft instead of creating another document. NEVER put large generated content directly in chat \u{2014} use this tool instead.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"title\":{\"type\":\"string\",\"description\":\"Document title\"},\"language\":{\"type\":\"string\",\"description\":\"Programming language or format (e.g. python, javascript, markdown, text)\"},\"content\":{\"type\":\"string\",\"description\":\"The document content\"}},\"required\":[\"title\",\"content\"]}",
        required: &["title", "content"],
        tags: &["native", "document"],
    },
    ToolSchema {
        name: "edit_document",
        description: "Edit a document OPEN IN THE EDITOR PANEL (created via create_document) \u{2014} NOT a file on disk. For files on disk (home folder, project files, anything with a path like ~/x.txt or /path/to/file) use edit_file instead. Targeted find-and-replace with multiple FIND/REPLACE pairs per call; use for any edit smaller than a full rewrite. Do NOT send the whole file back via update_document for small edits.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"edits\":{\"type\":\"array\",\"description\":\"List of find/replace edits (first match only per edit)\",\"items\":{\"type\":\"object\",\"properties\":{\"find\":{\"type\":\"string\",\"description\":\"Exact text to find in the document\"},\"replace\":{\"type\":\"string\",\"description\":\"Text to replace it with\"}},\"required\":[\"find\",\"replace\"]}}},\"required\":[\"edits\"]}",
        required: &["edits"],
        tags: &["native", "document"],
    },
    ToolSchema {
        name: "suggest_document",
        description: "Suggest improvements to the active document WITHOUT editing it. Creates inline comment bubbles the user can accept or reject. Use when the user asks for suggestions, review, improvements, or feedback.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"suggestions\":{\"type\":\"array\",\"description\":\"List of suggested changes with reasons\",\"items\":{\"type\":\"object\",\"properties\":{\"find\":{\"type\":\"string\",\"description\":\"Exact text in the document to suggest changing\"},\"replace\":{\"type\":\"string\",\"description\":\"Suggested replacement text\"},\"reason\":{\"type\":\"string\",\"description\":\"Brief explanation of why this change helps\"}},\"required\":[\"find\",\"replace\",\"reason\"]}}},\"required\":[\"suggestions\"]}",
        required: &["suggestions"],
        tags: &["native", "document"],
    },
    ToolSchema {
        name: "update_document",
        description: "Replace the ENTIRE active document. ONLY use for genuine full rewrites (>50% of lines changed). For any smaller change, use edit_document \u{2014} echoing back the whole file for small edits is wasteful.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"content\":{\"type\":\"string\",\"description\":\"Complete new document content\"}},\"required\":[\"content\"]}",
        required: &["content"],
        tags: &["native", "document"],
    },
    ToolSchema {
        name: "search_chats",
        description: "Search the user's past session transcripts by keyword. Use when the user asks about previous chats, past conversations, or when direct transcript evidence is better than persistent memory. Returns matching sessions with clickable links and nearby context.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"query\":{\"type\":\"string\",\"description\":\"Search keyword(s) to find in past conversations\"}},\"required\":[\"query\"]}",
        required: &["query"],
        tags: &["native", "session"],
    },
    ToolSchema {
        name: "chat_with_model",
        description: "Send a message to another AI model and get its response. Use for getting a second opinion, delegating subtasks, or AI-to-AI communication.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"model\":{\"type\":\"string\",\"description\":\"Model name (e.g. 'qwen3-32b') or model@endpoint_name\"},\"message\":{\"type\":\"string\",\"description\":\"The message to send to the model\"}},\"required\":[\"model\",\"message\"]}",
        required: &["model", "message"],
        tags: &["native", "model"],
    },
    ToolSchema {
        name: "create_session",
        description: "Create a new chat for ongoing conversations with a specific model. (The UI calls these 'chats'; 'session' is the internal term.)",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"name\":{\"type\":\"string\",\"description\":\"Name for the new chat\"},\"model\":{\"type\":\"string\",\"description\":\"Model name or model@endpoint_name\"}},\"required\":[\"name\",\"model\"]}",
        required: &["name", "model"],
        tags: &["native", "session"],
    },
    ToolSchema {
        name: "list_sessions",
        description: "List the user's chats (the UI calls them 'chats') as clickable markdown links. Use this to enumerate chats before opening, renaming, archiving, or deleting them. When replying to the user, preserve the returned [title](#session-id) links; do not strip them into plain text. Optionally filter by keyword.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"filter\":{\"type\":\"string\",\"description\":\"Optional keyword to filter chats by name\"}},\"required\":[]}",
        required: &[],
        tags: &["native", "session"],
    },
    ToolSchema {
        name: "send_to_session",
        description: "Send a new message to an existing live chat and get that chat model's response. Do not use this to retrieve, read, summarize, or inspect old chats; use search_chats or list_sessions for past chat evidence.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"session_id\":{\"type\":\"string\",\"description\":\"The id of the chat to send the message to\"},\"message\":{\"type\":\"string\",\"description\":\"The message to send\"}},\"required\":[\"session_id\",\"message\"]}",
        required: &["session_id", "message"],
        tags: &["native", "session"],
    },
    ToolSchema {
        name: "pipeline",
        description: "Run a multi-step AI pipeline where each model's output feeds the next. Example: Draft -> Critique -> Revise.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"steps\":{\"type\":\"array\",\"description\":\"Pipeline steps in order\",\"items\":{\"type\":\"object\",\"properties\":{\"model\":{\"type\":\"string\",\"description\":\"Model name for this step\"},\"instruction\":{\"type\":\"string\",\"description\":\"What this step should do\"}},\"required\":[\"model\",\"instruction\"]}}},\"required\":[\"steps\"]}",
        required: &["steps"],
        tags: &["native", "control"],
    },
    ToolSchema {
        name: "manage_session",
        description: "Manage a chat: rename, archive, unarchive, delete, mark important, truncate history, or fork it. (The UI calls these 'chats'; 'session' is the internal term.) For destructive actions like delete, call list_sessions first and pass the exact id returned there; never invent ids.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"action\":{\"type\":\"string\",\"enum\":[\"rename\",\"archive\",\"unarchive\",\"delete\",\"important\",\"unimportant\",\"truncate\",\"fork\"],\"description\":\"The action to perform\"},\"session_id\":{\"type\":\"string\",\"description\":\"Exact target chat id from list_sessions, or 'current' for the active chat where supported\"},\"value\":{\"type\":\"string\",\"description\":\"Action parameter: new name (rename), keep_count (truncate/fork)\"}},\"required\":[\"action\",\"session_id\"]}",
        required: &["action", "session_id"],
        tags: &["native", "session"],
    },
    ToolSchema {
        name: "manage_memory",
        description: "Manage the user's memory system: list, add, edit, delete, or search memories. Memories persist across sessions.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"action\":{\"type\":\"string\",\"enum\":[\"list\",\"add\",\"edit\",\"delete\",\"search\"],\"description\":\"The action to perform\"},\"text\":{\"type\":\"string\",\"description\":\"Memory text (for add/edit) or search query (for search)\"},\"memory_id\":{\"type\":\"string\",\"description\":\"Memory ID (for edit/delete)\"},\"category\":{\"type\":\"string\",\"enum\":[\"fact\",\"event\",\"contact\",\"preference\"],\"description\":\"Memory category (for add/list filter)\"}},\"required\":[\"action\"]}",
        required: &["action"],
        tags: &["native", "control"],
    },
    ToolSchema {
        name: "list_models",
        description: "List all available AI models across configured endpoints. Optionally filter by keyword.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"filter\":{\"type\":\"string\",\"description\":\"Optional keyword to filter models\"}},\"required\":[]}",
        required: &[],
        tags: &["native", "model"],
    },
    ToolSchema {
        name: "ui_control",
        description: "Control the user interface. Actions: toggle (turn tools on/off), open_panel (open a modal: documents/library, gallery, email, sessions, notes, memories/brain, skills, settings, cookbook), open_email_reply (open an email reply draft document; DOES NOT send. For 'write/draft a reply saying X', include body with the drafted reply), set_mode, switch_model, set_theme (built-in presets: dark, light, midnight, paper, cyberpunk, retrowave, forest, ocean, ume, copper, terminal, organs, lavender, gpt, claude, cute), create_theme (CREATE any custom theme with a name + colors object \u{2014} pick distinctive, evocative hex colors that match the requested aesthetic, NOT generic defaults. The theme auto-applies after creation). When a user asks for ANY theme not in the built-in preset list, ALWAYS use create_theme.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"action\":{\"type\":\"string\",\"enum\":[\"toggle\",\"open_panel\",\"open_email_reply\",\"set_mode\",\"switch_model\",\"set_theme\",\"create_theme\",\"get_toggles\"],\"description\":\"The UI action. Use set_theme for presets, create_theme to build a custom theme with any hex colors\"},\"name\":{\"type\":\"string\",\"description\":\"For toggle: web, bash, research, incognito, document_editor (aliases: shell, search, deepresearch, documents). For open_panel: documents, gallery, email, sessions, notes, brain/memories, skills, settings, cookbook. For open_email_reply: email UID. For set_theme: a preset theme name. For create_theme: the custom theme name.\"},\"value\":{\"type\":\"string\",\"description\":\"Value: on/off for toggle, agent/chat for set_mode, model name for switch_model, theme name for set_theme, or folder for open_email_reply\"},\"uid\":{\"type\":\"string\",\"description\":\"Email UID for open_email_reply\"},\"folder\":{\"type\":\"string\",\"description\":\"Email folder for open_email_reply (default INBOX)\"},\"mode\":{\"type\":\"string\",\"description\":\"Reply draft mode for open_email_reply: reply, reply-all, or ai-reply\"},\"body\":{\"type\":\"string\",\"description\":\"For open_email_reply: reply body to pre-fill. Required whenever the user told you what the reply should say. Opens a draft, does not send.\"},\"colors\":{\"type\":\"object\",\"description\":\"For create_theme: the theme colors\",\"properties\":{\"bg\":{\"type\":\"string\",\"description\":\"Background color (hex, e.g. #1a1a2e)\"},\"fg\":{\"type\":\"string\",\"description\":\"Foreground/text color (hex)\"},\"panel\":{\"type\":\"string\",\"description\":\"Panel/sidebar background color (hex)\"},\"border\":{\"type\":\"string\",\"description\":\"Border/divider color (hex)\"},\"accent\":{\"type\":\"string\",\"description\":\"Accent color for buttons, brand, highlights (hex)\"},\"userBubbleBg\":{\"type\":\"string\",\"description\":\"User chat bubble background (hex, optional)\"},\"aiBubbleBg\":{\"type\":\"string\",\"description\":\"AI chat bubble background (hex, optional)\"},\"bubbleBorder\":{\"type\":\"string\",\"description\":\"Chat bubble border color (hex, optional)\"},\"sidebarBg\":{\"type\":\"string\",\"description\":\"Sidebar background override (hex, optional)\"},\"sectionAccent\":{\"type\":\"string\",\"description\":\"Section header accent color (hex, optional)\"},\"brandColor\":{\"type\":\"string\",\"description\":\"Brand/logo color (hex, optional)\"},\"inputBg\":{\"type\":\"string\",\"description\":\"Chat input background (hex, optional)\"},\"inputBorder\":{\"type\":\"string\",\"description\":\"Chat input border (hex, optional)\"},\"sendBtnBg\":{\"type\":\"string\",\"description\":\"Send button background (hex, optional)\"},\"sendBtnHover\":{\"type\":\"string\",\"description\":\"Send button hover color (hex, optional)\"},\"codeBg\":{\"type\":\"string\",\"description\":\"Code block background (hex, optional)\"},\"codeFg\":{\"type\":\"string\",\"description\":\"Code block text color (hex, optional)\"},\"toggleBg\":{\"type\":\"string\",\"description\":\"Toggle switch off background (hex, optional)\"},\"toggleActive\":{\"type\":\"string\",\"description\":\"Toggle switch on color (hex, optional)\"},\"accentPrimary\":{\"type\":\"string\",\"description\":\"Primary accent override (hex, optional)\"},\"accentError\":{\"type\":\"string\",\"description\":\"Error/danger color (hex, optional)\"}},\"required\":[\"bg\",\"fg\",\"panel\",\"border\",\"accent\"]}},\"required\":[\"action\"]}",
        required: &["action"],
        tags: &["native", "control"],
    },
    ToolSchema {
        name: "ask_user",
        description: "Ask the user a multiple-choice question to get a decision or clarification when the task is genuinely ambiguous and the answer changes what you do next (e.g. pick between approaches, confirm an assumption, choose a target). The user sees clickable option buttons; calling this ENDS your turn and their selection arrives as your next message. Prefer sensible defaults over asking \u{2014} only ask when you truly cannot proceed well without the user's input. Do NOT use it to confirm irreversible/destructive actions that have a dedicated confirmation flow.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"question\":{\"type\":\"string\",\"description\":\"The question to ask. Be specific and self-contained.\"},\"options\":{\"type\":\"array\",\"description\":\"2-6 choices. Each is an object with a short `label` and an optional `description` explaining the trade-off.\",\"items\":{\"type\":\"object\",\"properties\":{\"label\":{\"type\":\"string\",\"description\":\"Concise choice text the user clicks (1-5 words).\"},\"description\":{\"type\":\"string\",\"description\":\"Optional one-line explanation of this choice.\"}},\"required\":[\"label\"]}},\"multi\":{\"type\":\"boolean\",\"description\":\"Set true ONLY when the question explicitly allows choosing more than one option. Otherwise omit it or set false. Default false.\"}},\"required\":[\"question\",\"options\"]}",
        required: &["question", "options"],
        tags: &["native", "control"],
    },
    ToolSchema {
        name: "update_plan",
        description: "Write back to the ACTIVE PLAN: mark steps done or revise them. Use this while executing an approved plan \u{2014} after you finish a step, call update_plan with the full checklist and that step marked `- [x]`; when the user asks to change the plan, call it with the revised checklist. The user's docked plan window updates live. Pass the COMPLETE checklist every time (not a diff). No effect if there is no active plan.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"plan\":{\"type\":\"string\",\"description\":\"The full updated plan as a GitHub-style markdown checklist \\u2014 one step per line, `- [ ]` for pending and `- [x]` for done. Always send the whole list.\"}},\"required\":[\"plan\"]}",
        required: &["plan"],
        tags: &["native", "control"],
    },
    ToolSchema {
        name: "manage_tasks",
        description: "Manage scheduled/automated tasks: list, create, edit, delete, pause, resume, or run tasks. Use this for ANY recurring/scheduled request ('every morning\u{2026}', 'each day at 7:30', 'daily summarize\u{2026}') \u{2014} create a task rather than doing it once. Task types: llm (AI runs a prompt), research (runs the deep-research pipeline on a question), or action (built-in automation). Triggers can be time-based or event-based.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"action\":{\"type\":\"string\",\"enum\":[\"list\",\"create\",\"edit\",\"delete\",\"pause\",\"resume\",\"run\"],\"description\":\"The action to perform\"},\"task_id\":{\"type\":\"string\",\"description\":\"Task ID (for edit/delete/pause/resume/run)\"},\"name\":{\"type\":\"string\",\"description\":\"Task name\"},\"prompt\":{\"type\":\"string\",\"description\":\"The instruction (for task_type=llm) or the research question (for task_type=research). Required for both.\"},\"task_type\":{\"type\":\"string\",\"enum\":[\"llm\",\"research\",\"action\"],\"description\":\"llm = AI runs your prompt; research = runs the deep-research pipeline on the prompt as a question; action = direct built-in function\"},\"action_name\":{\"type\":\"string\",\"enum\":[\"tidy_sessions\",\"tidy_documents\",\"consolidate_memory\",\"tidy_research\",\"summarize_emails\",\"draft_email_replies\",\"extract_email_events\",\"classify_events\",\"learn_sender_signatures\",\"test_skills\",\"audit_skills\",\"check_email_urgency\"],\"description\":\"Built-in action (for task_type=action)\"},\"trigger_type\":{\"type\":\"string\",\"enum\":[\"schedule\",\"event\"],\"description\":\"schedule = time-based, event = count-based\"},\"schedule\":{\"type\":\"string\",\"enum\":[\"once\",\"daily\",\"weekly\",\"monthly\"],\"description\":\"Schedule frequency (for trigger_type=schedule)\"},\"scheduled_time\":{\"type\":\"string\",\"description\":\"HH:MM in UTC (for schedule triggers). Convert the user's stated local time using the UTC offset given in the 'Current date and time' context.\"},\"scheduled_day\":{\"type\":\"integer\",\"description\":\"Day of week 0=Mon (weekly) or day of month (monthly)\"},\"trigger_event\":{\"type\":\"string\",\"enum\":[\"session_created\",\"message_sent\",\"document_created\",\"memory_added\",\"research_completed\",\"email_received\",\"skill_added\"],\"description\":\"Event name (for trigger_type=event)\"},\"trigger_count\":{\"type\":\"integer\",\"description\":\"Fire every N events (for trigger_type=event)\"},\"output_target\":{\"type\":\"string\",\"description\":\"Where results go. Defaults to 'session' (results land in a dedicated chat session the user reads) \\u2014 this is the right choice for 'summarize for me' / 'send to me'. Do NOT go hunting for the user's email address; only use an email MCP tool name here if the user explicitly asked to be emailed AND an address is already known.\"}},\"required\":[\"action\"]}",
        required: &["action"],
        tags: &["native", "control"],
    },
    ToolSchema {
        name: "manage_calendar",
        description: "Manage calendar events: list events in a date range, create, update, delete. Each event can carry a tag/category (event_type) and importance level. Resolve relative dates like today/tomorrow against the 'Current date and time' system context, then pass ISO 8601 datetimes in the user's local wall time; for all-day events set all_day=true and pass YYYY-MM-DD. For event reminders/alarms, pass reminder_minutes; the tool creates the Odysseus note reminder, so do not also call manage_notes for the same reminder. Do not set rrule for single-occurrence requests such as 'next Wednesday only'; use rrule only when the user explicitly wants recurrence.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"action\":{\"type\":\"string\",\"enum\":[\"list_events\",\"create_event\",\"update_event\",\"delete_event\",\"list_calendars\"],\"description\":\"Action to perform\"},\"summary\":{\"type\":\"string\",\"description\":\"Event title (for create/update)\"},\"dtstart\":{\"type\":\"string\",\"description\":\"Start ISO datetime, or YYYY-MM-DD if all_day\"},\"dtend\":{\"type\":\"string\",\"description\":\"End ISO datetime; defaults to +1h (or +1 day for all_day)\"},\"all_day\":{\"type\":\"boolean\",\"description\":\"Whether this is an all-day event\"},\"description\":{\"type\":\"string\",\"description\":\"Event description / notes\"},\"location\":{\"type\":\"string\",\"description\":\"Event location\"},\"uid\":{\"type\":\"string\",\"description\":\"Event UID (for update/delete)\"},\"calendar_href\":{\"type\":\"string\",\"description\":\"Specific calendar URL (optional; defaults to first calendar)\"},\"calendar\":{\"type\":\"string\",\"description\":\"Filter list_events by calendar name or href\"},\"start\":{\"type\":\"string\",\"description\":\"list_events range start (ISO datetime). Use this for month/week requests after resolving the date range; do not pass a loose query string. Prefer start; backend also accepts start_time, start_date, range_start, from, dtstart, since.\"},\"end\":{\"type\":\"string\",\"description\":\"list_events range end (ISO datetime). Use this for month/week requests after resolving the date range; defaults to +14 days only when no range is requested. Prefer end; backend also accepts end_time, end_date, range_end, to, dtend, until.\"},\"event_type\":{\"type\":\"string\",\"description\":\"Tag / category for the event. Common values: work, personal, health, travel, meal, social, admin, other. Aliases accepted: tag, category, type.\"},\"importance\":{\"type\":\"string\",\"enum\":[\"low\",\"normal\",\"high\",\"critical\"],\"description\":\"Priority level (defaults to 'normal')\"},\"reminder_minutes\":{\"type\":\"integer\",\"description\":\"For create_event: create an Odysseus reminder this many minutes before the event, e.g. 5 for 'reminder 5 min before'.\"},\"rrule\":{\"type\":\"string\",\"description\":\"Recurrence rule in iCalendar RRULE format, e.g. 'FREQ=WEEKLY;BYDAY=MO' for weekly on Monday. Use with create_event or update_event. For update_event, pass an explicit empty string to remove recurrence and make the event single-occurrence.\"}},\"required\":[\"action\"]}",
        required: &["action"],
        tags: &["native", "control"],
    },
    ToolSchema {
        name: "manage_notes",
        description: "Manage notes and checklists (Google Keep-style): list, view, add, update, delete, toggle_item. Use list/search to find candidate notes, then view with the note id when you need the full body. IMPORTANT: For to-do lists / checklists, set note_type='checklist' and pass the items as the `checklist_items` array \u{2014} do NOT serialize them into `content` as plain text. For freeform notes, use note_type='note' and put the body in `content`. `due_date` accepts natural language like 'tomorrow at 9am' (parsed in the user's timezone) and fires a notification \u{2014} do not also create a calendar event for the same reminder.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"action\":{\"type\":\"string\",\"enum\":[\"list\",\"search\",\"view\",\"add\",\"update\",\"delete\",\"toggle_item\"],\"description\":\"The action to perform\"},\"id\":{\"type\":\"string\",\"description\":\"Note id (for update/delete/toggle_item); 8-char prefix is fine\"},\"query\":{\"type\":\"string\",\"description\":\"Search text for action='search'\"},\"title\":{\"type\":\"string\",\"description\":\"Note title (for add/update)\"},\"content\":{\"type\":\"string\",\"description\":\"Freeform body text. Use this for note_type='note'. Do NOT use this for checklists \\u2014 pass `checklist_items` instead.\"},\"note_type\":{\"type\":\"string\",\"enum\":[\"note\",\"checklist\"],\"description\":\"'note' = freeform text in `content`. 'checklist' = structured to-do items in `checklist_items`. Defaults to 'checklist' if checklist_items is supplied, else 'note'.\"},\"checklist_items\":{\"type\":\"array\",\"items\":{\"type\":\"object\",\"properties\":{\"text\":{\"type\":\"string\",\"description\":\"The to-do item text\"},\"done\":{\"type\":\"boolean\",\"description\":\"Whether the item is checked off\"}},\"required\":[\"text\"]},\"description\":\"Checklist items for note_type='checklist'. Each item is {text, done}. REQUIRED for checklists \\u2014 leaving this empty produces a blank note.\"},\"color\":{\"type\":\"string\",\"description\":\"Optional color label (e.g. 'yellow', 'blue', 'green')\"},\"label\":{\"type\":\"string\",\"description\":\"Optional category label (also used as a list filter)\"},\"pinned\":{\"type\":\"boolean\",\"description\":\"Pin the note to the top\"},\"archived\":{\"type\":\"boolean\",\"description\":\"For update: archive/unarchive. For list: show archived notes when true.\"},\"due_date\":{\"type\":\"string\",\"description\":\"Reminder time. Accepts natural language ('tomorrow at 9am', '11pm today') or ISO 8601. Fires a notification at that time.\"},\"index\":{\"type\":\"integer\",\"description\":\"Checklist item index (for toggle_item, 0-based)\"}},\"required\":[\"action\"]}",
        required: &["action"],
        tags: &["native", "control"],
    },
    ToolSchema {
        name: "api_call",
        description: "Call a registered API integration (RSS reader, git forge, bookmark manager, smart home, etc.). Check the system context for available integrations and their endpoints.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"integration\":{\"type\":\"string\",\"description\":\"Integration name or ID (e.g. 'Miniflux', 'Gitea')\"},\"method\":{\"type\":\"string\",\"enum\":[\"GET\",\"POST\",\"PUT\",\"PATCH\",\"DELETE\"],\"description\":\"HTTP method\"},\"path\":{\"type\":\"string\",\"description\":\"API endpoint path (e.g. '/v1/entries?status=unread&limit=20')\"},\"body\":{\"type\":\"object\",\"description\":\"JSON request body (for POST/PUT/PATCH)\"}},\"required\":[\"integration\",\"method\",\"path\"]}",
        required: &["integration", "method", "path"],
        tags: &["native", "control"],
    },
    ToolSchema {
        name: "ask_teacher",
        description: "Ask a more capable AI model for help when stuck on a difficult problem. The teacher provides guidance that can be saved as a learned skill.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"model\":{\"type\":\"string\",\"description\":\"Teacher model name (e.g. 'claude-sonnet-4') or 'auto' for configured default\"},\"problem\":{\"type\":\"string\",\"description\":\"Describe the problem or question you need help with\"}},\"required\":[\"problem\"]}",
        required: &["problem"],
        tags: &["native", "model"],
    },
    ToolSchema {
        name: "manage_skills",
        description: "Read or modify the user's skill library. Skills are SKILL.md files (YAML frontmatter + structured body: When to Use / Procedure / Pitfalls / Verification) and follow a draft \u{2192} published lifecycle. Use progressive disclosure: 'list' to see what exists, 'view' to load full content for a single skill, 'view_ref' for sub-files. Use 'patch' for surgical text edits and 'edit' for full rewrites. 'publish' once you've verified the procedure works. For add, always provide an explicit name slug and only tell the user the exact name returned by the tool.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"action\":{\"type\":\"string\",\"enum\":[\"list\",\"view\",\"view_ref\",\"add\",\"edit\",\"patch\",\"publish\",\"delete\",\"search\"],\"description\":\"list = name+description summary; view = full SKILL.md; view_ref = sub-file under the skill dir; add = create; edit = full rewrite (content); patch = old_string\\u2192new_string; publish = flip status; delete; search = relevance match on published skills.\"},\"name\":{\"type\":\"string\",\"description\":\"Slug/name of the skill. Required for add/view/view_ref/edit/patch/publish/delete. For add, choose the exact kebab-case name the user should see and report only the returned name.\"},\"path\":{\"type\":\"string\",\"description\":\"Sub-path under the skill directory for view_ref (e.g. 'references/example.md').\"},\"description\":{\"type\":\"string\",\"description\":\"One-line summary surfaced in the skills index (for add).\"},\"category\":{\"type\":\"string\",\"description\":\"Organizational grouping like 'dev', 'email', 'system' (for add).\"},\"when_to_use\":{\"type\":\"string\",\"description\":\"Trigger conditions in plain English (for add).\"},\"procedure\":{\"type\":\"array\",\"items\":{\"type\":\"string\"},\"description\":\"Numbered steps (for add).\"},\"pitfalls\":{\"type\":\"array\",\"items\":{\"type\":\"string\"},\"description\":\"Known failure modes + recovery (for add).\"},\"verification\":{\"type\":\"array\",\"items\":{\"type\":\"string\"},\"description\":\"How to confirm the procedure succeeded (for add).\"},\"tags\":{\"type\":\"array\",\"items\":{\"type\":\"string\"},\"description\":\"Keyword tags (for add).\"},\"platforms\":{\"type\":\"array\",\"items\":{\"type\":\"string\"},\"description\":\"Restrict to OSes (for add).\"},\"requires_toolsets\":{\"type\":\"array\",\"items\":{\"type\":\"string\"},\"description\":\"Hide unless these toolsets are active (for add).\"},\"fallback_for_toolsets\":{\"type\":\"array\",\"items\":{\"type\":\"string\"},\"description\":\"Hide when these toolsets are active (for add).\"},\"status\":{\"type\":\"string\",\"enum\":[\"draft\",\"published\"],\"description\":\"Defaults to 'draft' on add.\"},\"version\":{\"type\":\"string\",\"description\":\"Semver-ish, e.g. '1.0.0' (for add).\"},\"confidence\":{\"type\":\"number\",\"description\":\"0-1 (for add/publish).\"},\"content\":{\"type\":\"string\",\"description\":\"Full SKILL.md text (for edit).\"},\"old_string\":{\"type\":\"string\",\"description\":\"Exact substring to replace (for patch). Must appear exactly once.\"},\"new_string\":{\"type\":\"string\",\"description\":\"Replacement text (for patch).\"},\"query\":{\"type\":\"string\",\"description\":\"Search query (for search).\"}},\"required\":[\"action\"]}",
        required: &["action"],
        tags: &["native", "control"],
    },
    ToolSchema {
        name: "manage_endpoints",
        description: "Manage model API endpoints: list configured endpoints, add new ones, delete, enable or disable them.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"action\":{\"type\":\"string\",\"enum\":[\"list\",\"add\",\"delete\",\"enable\",\"disable\"]},\"endpoint_id\":{\"type\":\"string\",\"description\":\"Endpoint ID (for delete/enable/disable)\"},\"name\":{\"type\":\"string\",\"description\":\"Display name (for add)\"},\"base_url\":{\"type\":\"string\",\"description\":\"API base URL e.g. https://api.openai.com/v1 (for add)\"},\"api_key\":{\"type\":\"string\",\"description\":\"API key (for add)\"}},\"required\":[\"action\"]}",
        required: &["action"],
        tags: &["native", "control"],
    },
    ToolSchema {
        name: "manage_mcp",
        description: "Manage MCP (Model Context Protocol) tool servers: list servers and their tools, add new servers, delete, enable/disable, reconnect, or list all available tools.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"action\":{\"type\":\"string\",\"enum\":[\"list\",\"add\",\"delete\",\"enable\",\"disable\",\"reconnect\",\"list_tools\"]},\"server_id\":{\"type\":\"string\",\"description\":\"Server ID (for delete/enable/disable/reconnect)\"},\"name\":{\"type\":\"string\",\"description\":\"Server name (for add)\"},\"command\":{\"type\":\"string\",\"description\":\"Command to run e.g. npx (for add)\"},\"args\":{\"type\":\"array\",\"items\":{\"type\":\"string\"},\"description\":\"Command arguments (for add)\"},\"env\":{\"type\":\"object\",\"description\":\"Environment variables (for add)\"}},\"required\":[\"action\"]}",
        required: &["action"],
        tags: &["native", "control"],
    },
    ToolSchema {
        name: "manage_webhooks",
        description: "Manage webhooks: list, add, delete, enable or disable webhook endpoints.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"action\":{\"type\":\"string\",\"enum\":[\"list\",\"add\",\"delete\",\"enable\",\"disable\"]},\"webhook_id\":{\"type\":\"string\",\"description\":\"Webhook ID (for delete/enable/disable)\"},\"name\":{\"type\":\"string\",\"description\":\"Webhook name (for add)\"},\"url\":{\"type\":\"string\",\"description\":\"Webhook URL (for add)\"},\"events\":{\"type\":\"string\",\"description\":\"Comma-separated event names (for add)\"}},\"required\":[\"action\"]}",
        required: &["action"],
        tags: &["native", "control"],
    },
    ToolSchema {
        name: "manage_tokens",
        description: "Manage API access tokens: list existing tokens, create new ones, or delete them.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"action\":{\"type\":\"string\",\"enum\":[\"list\",\"create\",\"delete\"]},\"token_id\":{\"type\":\"string\",\"description\":\"Token ID (for delete)\"},\"name\":{\"type\":\"string\",\"description\":\"Token name (for create)\"}},\"required\":[\"action\"]}",
        required: &["action"],
        tags: &["native", "control"],
    },
    ToolSchema {
        name: "manage_documents",
        description: "Manage documents: list all documents (with optional search/language filter), delete documents, or run tidy cleanup.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"action\":{\"type\":\"string\",\"enum\":[\"list\",\"delete\",\"tidy\"]},\"document_id\":{\"type\":\"string\",\"description\":\"Document ID (for delete)\"},\"search\":{\"type\":\"string\",\"description\":\"Search query (for list)\"},\"language\":{\"type\":\"string\",\"description\":\"Filter by language (for list)\"},\"limit\":{\"type\":\"integer\",\"description\":\"Max results (for list, default 50)\"}},\"required\":[\"action\"]}",
        required: &["action"],
        tags: &["native", "document"],
    },
    ToolSchema {
        name: "manage_settings",
        description: "Manage user preferences and settings. Use `disable_tool`/`enable_tool`/`list_tools` to turn individual tools on or off globally (e.g. shell, search, browser, documents, memory, skills, images, tasks, notes, calendar, email). Use list/get/set/delete for free-form preferences.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"action\":{\"type\":\"string\",\"enum\":[\"list\",\"get\",\"set\",\"delete\",\"disable_tool\",\"enable_tool\",\"list_tools\"]},\"key\":{\"type\":\"string\",\"description\":\"Setting key (for get/set/delete)\"},\"value\":{\"description\":\"Setting value (for set) \\u2014 can be string, number, boolean, or object\"},\"tool\":{\"type\":\"string\",\"description\":\"Tool name to disable/enable (for disable_tool/enable_tool). Accepts aliases: shell, search, browser, documents, memory, skills, images, tasks, notes, calendar, email \\u2014 or a raw tool name like 'bash' or 'web_search'.\"}},\"required\":[\"action\"]}",
        required: &["action"],
        tags: &["native", "control"],
    },
    ToolSchema {
        name: "download_model",
        description: "Download a HuggingFace model to a server. If `host` is omitted, defaults to the cookbook's currently-selected server (NOT localhost) \u{2014} call list_cookbook_servers first if you're unsure where it should go.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"repo_id\":{\"type\":\"string\",\"description\":\"HuggingFace repo (e.g. 'Qwen/Qwen3-8B')\"},\"host\":{\"type\":\"string\",\"description\":\"Target server \\u2014 use the friendly NAME from list_cookbook_servers (e.g. 'gpu-box', 'workstation') or a raw user@host. Omit to use the cookbook's selected default server.\"},\"local\":{\"type\":\"boolean\",\"description\":\"Force download to THIS machine (localhost) instead of the default remote server.\"},\"include\":{\"type\":\"string\",\"description\":\"Glob filter for specific files (e.g. '*Q4_K_M*')\"}},\"required\":[\"repo_id\"]}",
        required: &["repo_id"],
        tags: &["native", "model"],
    },
    ToolSchema {
        name: "serve_model",
        description: "Start serving a model with vLLM, SGLang, llama.cpp, Ollama, MLX Image, or Diffusers. If `host` is omitted, defaults to the cookbook's selected server (not localhost). For MLX image models on Apple Silicon use `python3 scripts/mlx_image_server.py --model <repo> --port 8100`; for non-MLX image/inpainting/diffusion models use `python3 scripts/diffusion_server.py --model <repo> --port 8100`. Never serve image models with `mlx_lm.server`; that is only for text/chat MLX models. After launching, call list_served_models to check readiness/errors; if it reports a diagnosis with retry suggestions, retry via serve_model using the suggested adjusted cmd.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"repo_id\":{\"type\":\"string\",\"description\":\"Model repo (e.g. 'Qwen/Qwen3-8B')\"},\"cmd\":{\"type\":\"string\",\"description\":\"Full serve command (e.g. 'vllm serve <repo> --port 8000 --tp 2', 'python3 -m sglang.launch_server --model-path <repo> --port 30000', for MLX image models: 'python3 scripts/mlx_image_server.py --model <repo> --port 8100', or for non-MLX image models: 'python3 scripts/diffusion_server.py --model <repo> --port 8100')\"},\"host\":{\"type\":\"string\",\"description\":\"Target server \\u2014 friendly NAME from list_cookbook_servers (e.g. 'gpu-box', 'workstation') or raw user@host. Omit to use the cookbook's selected default.\"},\"local\":{\"type\":\"boolean\",\"description\":\"Force serve on THIS machine instead of the default remote server.\"}},\"required\":[\"repo_id\",\"cmd\"]}",
        required: &["repo_id", "cmd"],
        tags: &["native", "model"],
    },
    ToolSchema {
        name: "list_served_models",
        description: "List currently running model servers with status, model name, port, throughput, and structured Cookbook diagnoses. If a serve failed, this includes recent logs plus retry suggestions/adjusted commands the agent can use with serve_model.",
        parameters_json: "{\"type\":\"object\",\"properties\":{}}",
        required: &[],
        tags: &["native", "model"],
    },
    ToolSchema {
        name: "stop_served_model",
        description: "Stop a running model server.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"session_id\":{\"type\":\"string\",\"description\":\"Tmux session ID of the server to stop\"}},\"required\":[\"session_id\"]}",
        required: &["session_id"],
        tags: &["native", "model"],
    },
    ToolSchema {
        name: "tail_serve_output",
        description: "Read the last N lines of a cookbook serve/download task's tmux pane. Use ONLY in this exact sequence: (1) the user asked to serve a model, (2) you launched it via serve_model, (3) list_served_models reports the NEW task as crashed/error, (4) call tail_serve_output on the new sessionId to find the root cause, (5) call serve_model again with adjusted flags. DO NOT call this on old stopped/completed download tasks \u{2014} they are historical and won't tell you anything about the current attempt. DO NOT investigate past failures before launching; the environment may have changed since.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"session_id\":{\"type\":\"string\",\"description\":\"Tmux session id from list_served_models (e.g. 'serve-abc12345', 'cookbook-a1b2c3d4').\"},\"tail\":{\"type\":\"integer\",\"description\":\"How many lines of pane scrollback to fetch (default 300, max 4000). Bump this if the error in the visible tail references an earlier line ('see root cause above').\"}},\"required\":[\"session_id\"]}",
        required: &["session_id"],
        tags: &["native", "native"],
    },
    ToolSchema {
        name: "list_downloads",
        description: "List in-progress model downloads in the Cookbook. Shows each download's model name, phase, percent (if available), session ID, and remote host.",
        parameters_json: "{\"type\":\"object\",\"properties\":{}}",
        required: &[],
        tags: &["native", "model"],
    },
    ToolSchema {
        name: "cancel_download",
        description: "Cancel an in-progress model download by killing its tmux session. Use list_downloads first to get the session_id.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"session_id\":{\"type\":\"string\",\"description\":\"Tmux session ID from list_downloads (e.g. 'cookbook-a1b2c3d4')\"}},\"required\":[\"session_id\"]}",
        required: &["session_id"],
        tags: &["native", "model"],
    },
    ToolSchema {
        name: "search_hf_models",
        description: "Search HuggingFace for models matching a query. Returns a ranked list of repo IDs, sizes (when available), and download counts. Use this when the user wants to find a model to download.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"query\":{\"type\":\"string\",\"description\":\"Search terms (e.g. 'Qwen 8B', 'flux', 'llama-3 instruct')\"},\"limit\":{\"type\":\"integer\",\"description\":\"Max results (default 10)\"}},\"required\":[]}",
        required: &[],
        tags: &["native", "web"],
    },
    ToolSchema {
        name: "list_cookbook_servers",
        description: "List the cookbook's configured servers (remote GPU boxes + local) and the current default host. Call this before download_model/serve_model when the user didn't specify a host, so models go to the right machine (where the GPUs and model cache are) instead of localhost. If multiple servers and intent is ambiguous, show them and ask the user which.",
        parameters_json: "{\"type\":\"object\",\"properties\":{}}",
        required: &[],
        tags: &["native", "model"],
    },
    ToolSchema {
        name: "list_serve_presets",
        description: "List saved Cookbook serve presets. Each preset is a launch template (name, model, host, port, tmux cmd) the user previously saved from the UI. Call this BEFORE raw serve_model when the user asks to launch a model by name manually.",
        parameters_json: "{\"type\":\"object\",\"properties\":{}}",
        required: &[],
        tags: &["native", "model"],
    },
    ToolSchema {
        name: "adopt_served_model",
        description: "Register an existing tmux model server (started manually or outside the cookbook flow) into Cookbook tracking, AND add it as a chat endpoint. Use when the user (or you) launched something via ssh+tmux and now want it visible in the UI / stoppable via stop_served_model / usable in the model picker. Verifies the tmux session + port respond before adding.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"host\":{\"type\":\"string\",\"description\":\"Remote host in user@host form (e.g. 'user@192.0.2.10'). Omit for localhost.\"},\"tmux_session\":{\"type\":\"string\",\"description\":\"Existing tmux session name (e.g. 'minimax-m27')\"},\"model\":{\"type\":\"string\",\"description\":\"Model repo_id or display name (e.g. 'cyankiwi/MiniMax-M2.7-AWQ-4bit')\"},\"port\":{\"type\":\"integer\",\"description\":\"Port the server is listening on (default 8000)\"},\"name\":{\"type\":\"string\",\"description\":\"Optional display name (defaults to model basename)\"},\"add_endpoint\":{\"type\":\"boolean\",\"description\":\"Also register as a chat endpoint (default true)\"}},\"required\":[\"tmux_session\",\"model\"]}",
        required: &["tmux_session", "model"],
        tags: &["native", "model"],
    },
    ToolSchema {
        name: "serve_preset",
        description: "Launch a saved Cookbook serve preset by name. Reuses the exact tmux command + host the user saved before. This is the preferred way to start a known model (SD3.5, vLLM presets, etc.) \u{2014} don't fabricate launch commands when a preset exists.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"name\":{\"type\":\"string\",\"description\":\"Preset name (exact or case-insensitive substring of one returned by list_serve_presets)\"}},\"required\":[\"name\"]}",
        required: &["name"],
        tags: &["native", "model"],
    },
    ToolSchema {
        name: "list_cached_models",
        description: "List models already cached on disk locally or on a remote server. `host` accepts friendly Cookbook server names from list_cookbook_servers (for example workstation) or raw user@host. Also reports completed Cookbook download tasks when the filesystem cache scan cannot locate the HF cache path.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"host\":{\"type\":\"string\",\"description\":\"Friendly Cookbook server name (e.g. 'workstation', 'gpu-box') or raw remote host (e.g. 'user@gpu-box'). Omit for local.\"},\"model_dir\":{\"type\":\"string\",\"description\":\"Comma-separated additional model directories to scan beyond ~/.cache/huggingface/hub\"},\"ssh_port\":{\"type\":\"string\",\"description\":\"SSH port for remote host (default 22)\"},\"platform\":{\"type\":\"string\",\"enum\":[\"linux\",\"windows\"],\"description\":\"Remote platform\"}},\"required\":[]}",
        required: &[],
        tags: &["native", "model"],
    },
    ToolSchema {
        name: "app_api",
        description: "Generic loopback to allowed internal Odysseus endpoints. Use this when there's no named tool for what the user wants. Hits the same routes the UI buttons hit (cookbook, gallery, library/documents, memory, notes, calendar, tasks, settings, themes, research, compare, etc.). action='endpoints' returns the OpenAPI surface (use `filter` to narrow). action='call' (default) takes method+path+body. Sensitive auth/user/admin/shell paths and host-control Cookbook mutation routes are blocked for safety. Do not use for shell commands; use named command tooling instead. Do not use for package installs, engine rebuilds, PID signalling, or email account discovery; use list_email_accounts for email accounts because /api/email/accounts is owner-filtered in tool context.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"action\":{\"type\":\"string\",\"enum\":[\"call\",\"endpoints\"],\"description\":\"'call' to hit an endpoint, 'endpoints' to list what's available\"},\"path\":{\"type\":\"string\",\"description\":\"Endpoint path starting with /api/ (e.g. '/api/cookbook/gpus', '/api/gallery/list', '/api/calendar/events')\"},\"method\":{\"type\":\"string\",\"enum\":[\"GET\",\"POST\",\"PUT\",\"PATCH\",\"DELETE\"],\"description\":\"HTTP method (default GET)\"},\"body\":{\"type\":\"object\",\"description\":\"JSON request body for POST/PUT/PATCH\"},\"query\":{\"type\":\"object\",\"description\":\"Querystring params as a key-value object\"},\"filter\":{\"type\":\"string\",\"description\":\"For action=endpoints: substring to filter paths/summaries (e.g. 'cookbook', 'gallery')\"}},\"required\":[\"action\"]}",
        required: &["action"],
        tags: &["native", "control"],
    },
    ToolSchema {
        name: "edit_image",
        description: "Edit a gallery image: upscale, remove background, inpaint, or harmonize.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"image_id\":{\"type\":\"string\",\"description\":\"Gallery image ID\"},\"action\":{\"type\":\"string\",\"enum\":[\"upscale\",\"rembg\",\"inpaint\",\"harmonize\"],\"description\":\"Edit action\"},\"prompt\":{\"type\":\"string\",\"description\":\"For inpaint: what to fill the masked area with\"},\"scale\":{\"type\":\"number\",\"description\":\"For upscale: scale factor (default 2)\"}},\"required\":[\"image_id\",\"action\"]}",
        required: &["image_id", "action"],
        tags: &["native", "model"],
    },
    ToolSchema {
        name: "trigger_research",
        description: "Start a deep research task on a topic. Returns a task ID for tracking.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"topic\":{\"type\":\"string\",\"description\":\"Research question or topic\"}},\"required\":[\"topic\"]}",
        required: &["topic"],
        tags: &["native", "model"],
    },
    ToolSchema {
        name: "resolve_contact",
        description: "Look up a contact by name. Searches CardDAV address book and sent email history. Returns email addresses (when available) or phone numbers. Use when the user says 'message [name]', 'email [name]', or asks for someone's contact details.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"name\":{\"type\":\"string\",\"description\":\"Person's name to search for\"}},\"required\":[\"name\"]}",
        required: &["name"],
        tags: &["native", "native"],
    },
    ToolSchema {
        name: "manage_contact",
        description: "Create, update, delete, or list the user's CardDAV contacts. Use to save a new contact, update an existing one (email/phone/address), or remove one. Add does not require email: name + phone or name + address is valid. For update/delete you need the contact's uid \u{2014} call action='list' first to find it. Writes go through the same dedupe + validation as the Contacts UI.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"action\":{\"type\":\"string\",\"enum\":[\"list\",\"add\",\"update\",\"delete\"],\"description\":\"list = show all contacts (with uids); add = create; update = edit by uid; delete = remove by uid.\"},\"uid\":{\"type\":\"string\",\"description\":\"Contact UID (required for update/delete; get it from action=list).\"},\"name\":{\"type\":\"string\",\"description\":\"Contact's display name (for add/update).\"},\"email\":{\"type\":\"string\",\"description\":\"Single email address (convenience for add, or the primary email for update). Optional when phone or address is provided.\"},\"emails\":{\"type\":\"array\",\"items\":{\"type\":\"string\"},\"description\":\"Full list of email addresses (first is primary).\"},\"phones\":{\"type\":\"array\",\"items\":{\"type\":\"string\"},\"description\":\"Full list of phone numbers. Valid for add/update.\"},\"address\":{\"type\":\"string\",\"description\":\"Postal/mailing address as a single human-readable string.\"}},\"required\":[\"action\"]}",
        required: &["action"],
        tags: &["native", "control"],
    },
    ToolSchema {
        name: "list_email_accounts",
        description: "List configured email accounts. Use this before checking mail when the user names a mailbox/account such as Gmail, work, or a custom domain, then pass the returned account name/email/id to the other email tools.",
        parameters_json: "{\"type\":\"object\",\"properties\":{}}",
        required: &[],
        tags: &["native", "email"],
    },
    ToolSchema {
        name: "send_email",
        description: "Send a new email. Use resolve_contact first if you only have a name and need to find the email address. If multiple accounts exist, pass account from list_email_accounts.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"to\":{\"type\":\"string\",\"description\":\"Recipient email address\"},\"subject\":{\"type\":\"string\",\"description\":\"Email subject line\"},\"body\":{\"type\":\"string\",\"description\":\"Email body text\"},\"account\":{\"type\":\"string\",\"description\":\"Optional account name/email/id from list_email_accounts, e.g. Gmail or user@example.com\"}},\"required\":[\"to\",\"subject\",\"body\"]}",
        required: &["to", "subject", "body"],
        tags: &["native", "email"],
    },
    ToolSchema {
        name: "list_emails",
        description: "List emails from an account/folder, newest first. Returns subject, sender, date, UID, and account for each email. Use list_email_accounts first when the user mentions Gmail/work/a custom mailbox. For last/latest/newest email requests, use max_results=1 and unread_only=false.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"folder\":{\"type\":\"string\",\"description\":\"IMAP folder (default: INBOX)\"},\"max_results\":{\"type\":\"integer\",\"description\":\"Max emails to return (default: 20)\"},\"limit\":{\"type\":\"integer\",\"description\":\"Backward-compatible alias for max_results\"},\"unread_only\":{\"type\":\"boolean\",\"description\":\"Only show unread emails. Default false; set true only when the user asks for unread emails.\"},\"unresponded_only\":{\"type\":\"boolean\",\"description\":\"Only show unanswered emails. Default false.\"},\"account\":{\"type\":\"string\",\"description\":\"Optional account name/email/id from list_email_accounts, e.g. Gmail or user@example.com\"}}}",
        required: &[],
        tags: &["native", "email"],
    },
    ToolSchema {
        name: "read_email",
        description: "Read the full content of a specific email by UID.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"uid\":{\"type\":\"string\",\"description\":\"Email UID to read\"},\"folder\":{\"type\":\"string\",\"description\":\"IMAP folder (default: INBOX)\"},\"account\":{\"type\":\"string\",\"description\":\"Optional account name/email/id from list_email_accounts, especially when the UID came from a non-default mailbox\"}},\"required\":[\"uid\"]}",
        required: &["uid"],
        tags: &["native", "email"],
    },
    ToolSchema {
        name: "scan_email_unsubscribes",
        description: "Scan recent email headers for likely spam/newsletter unsubscribe candidates. Does not unsubscribe anything. Review candidates with the user before acting; mailto methods can be executed with unsubscribe_email, web URL methods require browser/web tools after approval.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"folder\":{\"type\":\"string\",\"description\":\"IMAP folder to scan (default: INBOX)\"},\"limit\":{\"type\":\"integer\",\"description\":\"Maximum candidates to return (default: 25)\"},\"max_scan\":{\"type\":\"integer\",\"description\":\"How many newest emails to inspect (default: 150)\"},\"account\":{\"type\":\"string\",\"description\":\"Optional account name/email/id from list_email_accounts\"}}}",
        required: &[],
        tags: &["native", "email"],
    },
    ToolSchema {
        name: "unsubscribe_email",
        description: "Execute one approved unsubscribe action for an email UID. Safe mailto List-Unsubscribe methods are sent/staged. Web URL methods return a requires-browser instruction and exact URL; use browser/web tools only after user approval.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"uid\":{\"type\":\"string\",\"description\":\"Email UID from scan_email_unsubscribes/list_emails\"},\"folder\":{\"type\":\"string\",\"description\":\"IMAP folder (default: INBOX)\"},\"method_index\":{\"type\":\"integer\",\"description\":\"Method index from scan_email_unsubscribes (default: 0)\"},\"allow_web\":{\"type\":\"boolean\",\"description\":\"Return browser/web instructions when selected method is URL\"},\"account\":{\"type\":\"string\",\"description\":\"Optional account name/email/id from list_email_accounts\"}},\"required\":[\"uid\"]}",
        required: &["uid"],
        tags: &["native", "email"],
    },
    ToolSchema {
        name: "reply_to_email",
        description: "SEND a reply email immediately by UID. Do not use this when the user asks to write/draft/open/start a reply; use ui_control action=open_email_reply with body instead so the user can review. Only use when the user explicitly says to send now. Use the exact UID from the latest read_email/list_emails result; never invent UID 1. Automatically threads with In-Reply-To/References headers.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"uid\":{\"type\":\"string\",\"description\":\"Exact UID of the email to reply to from list_emails/read_email; never invent UID 1\"},\"body\":{\"type\":\"string\",\"description\":\"Reply body text\"},\"folder\":{\"type\":\"string\",\"description\":\"IMAP folder (default: INBOX)\"},\"account\":{\"type\":\"string\",\"description\":\"Optional account name/email/id from list_email_accounts, especially when the UID came from a non-default mailbox\"}},\"required\":[\"uid\",\"body\"]}",
        required: &["uid", "body"],
        tags: &["native", "email"],
    },
    ToolSchema {
        name: "bulk_email",
        description: "Perform one action on many emails at once. Use this for 'delete all those', 'archive these', 'mark all read', or any bulk operation after list_emails. Always pass account when the listed emails came from a named account such as Gmail.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"action\":{\"type\":\"string\",\"enum\":[\"mark_read\",\"mark_unread\",\"archive\",\"delete\",\"junk\"],\"description\":\"Bulk action to perform\"},\"uids\":{\"type\":\"array\",\"items\":{\"type\":\"string\"},\"description\":\"UIDs from the latest list_emails result\"},\"all_unread\":{\"type\":\"boolean\",\"description\":\"Operate on all unread messages in folder instead of explicit UIDs\"},\"folder\":{\"type\":\"string\",\"description\":\"IMAP folder (default: INBOX)\"},\"permanent\":{\"type\":\"boolean\",\"description\":\"For delete: hard-delete instead of moving to Trash\"},\"account\":{\"type\":\"string\",\"description\":\"Account name/email/id from list_email_accounts, e.g. Gmail or user@example.com\"}},\"required\":[\"action\"]}",
        required: &["action"],
        tags: &["native", "email"],
    },
    ToolSchema {
        name: "delete_email",
        description: "Delete one email by UID. For multiple messages, use bulk_email instead. Always pass account when the email came from a named account such as Gmail.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"uid\":{\"type\":\"string\",\"description\":\"Email UID from list_emails/read_email\"},\"folder\":{\"type\":\"string\",\"description\":\"IMAP folder (default: INBOX)\"},\"permanent\":{\"type\":\"boolean\",\"description\":\"Hard-delete instead of moving to Trash\"},\"account\":{\"type\":\"string\",\"description\":\"Account name/email/id from list_email_accounts\"}},\"required\":[\"uid\"]}",
        required: &["uid"],
        tags: &["native", "email"],
    },
    ToolSchema {
        name: "archive_email",
        description: "Archive one email by UID. For multiple messages, use bulk_email instead. Always pass account when the email came from a named account such as Gmail.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"uid\":{\"type\":\"string\",\"description\":\"Email UID from list_emails/read_email\"},\"folder\":{\"type\":\"string\",\"description\":\"IMAP folder (default: INBOX)\"},\"account\":{\"type\":\"string\",\"description\":\"Account name/email/id from list_email_accounts\"}},\"required\":[\"uid\"]}",
        required: &["uid"],
        tags: &["native", "email"],
    },
    ToolSchema {
        name: "mark_email_read",
        description: "Mark one email as read or unread by UID. For multiple messages, use bulk_email instead. Always pass account when the email came from a named account such as Gmail.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"uid\":{\"type\":\"string\",\"description\":\"Email UID from list_emails/read_email\"},\"folder\":{\"type\":\"string\",\"description\":\"IMAP folder (default: INBOX)\"},\"read\":{\"type\":\"boolean\",\"description\":\"True marks read; false marks unread\"},\"account\":{\"type\":\"string\",\"description\":\"Account name/email/id from list_email_accounts\"}},\"required\":[\"uid\"]}",
        required: &["uid"],
        tags: &["native", "email"],
    },
    ToolSchema {
        name: "manage_bg_jobs",
        description: "Inspect and control detached background `bash` jobs (started with the `#!bg` marker). action='list' shows this chat's jobs with id/status/age/command; action='output' returns a job's captured output so far (use for a still-running job, or to re-read a finished one); action='kill' terminates a runaway job's process tree instead of waiting out its max-runtime. output and kill need job_id from list.",
        parameters_json: "{\"type\":\"object\",\"properties\":{\"action\":{\"type\":\"string\",\"enum\":[\"list\",\"output\",\"kill\"],\"description\":\"list | output | kill (default: list)\"},\"job_id\":{\"type\":\"string\",\"description\":\"Background job id (required for output/kill; from action='list')\"}},\"required\":[\"action\"]}",
        required: &["action"],
        tags: &["native", "filesystem"],
    },
];

/// Tool types that trigger execution (ported from `TOOL_TAGS`).
pub static TOOL_TAGS: &[&str] = &[
    "adopt_served_model",
    "ai_draft_email_reply",
    "api_call",
    "app_api",
    "apply_patch",
    "archive_email",
    "ask_teacher",
    "ask_user",
    "bash",
    "bulk_email",
    "cancel_download",
    "chat_with_model",
    "create_document",
    "create_session",
    "delete_email",
    "download_attachment",
    "download_model",
    "draft_email",
    "draft_email_reply",
    "edit_document",
    "edit_file",
    "edit_image",
    "generate_image",
    "get_workspace",
    "glob",
    "grep",
    "list_cached_models",
    "list_cookbook_servers",
    "list_downloads",
    "list_email_accounts",
    "list_emails",
    "list_models",
    "list_serve_presets",
    "list_served_models",
    "list_sessions",
    "ls",
    "manage_bg_jobs",
    "manage_calendar",
    "manage_contact",
    "manage_documents",
    "manage_endpoints",
    "manage_mcp",
    "manage_memory",
    "manage_notes",
    "manage_research",
    "manage_session",
    "manage_settings",
    "manage_skills",
    "manage_tasks",
    "manage_tokens",
    "manage_webhooks",
    "mark_email_read",
    "pipeline",
    "python",
    "read_email",
    "read_file",
    "reply_to_email",
    "resolve_contact",
    "scan_email_unsubscribes",
    "search_chats",
    "search_emails",
    "search_hf_models",
    "send_email",
    "send_to_session",
    "serve_model",
    "serve_preset",
    "stop_served_model",
    "suggest_document",
    "todowrite",
    "trigger_research",
    "ui_control",
    "unsubscribe_email",
    "update_document",
    "update_plan",
    "web_fetch",
    "web_search",
    "write_file",
];

/// Required-argument alternatives for native tools.
pub static REQUIRED_NATIVE_TOOL_ARGS: &[(&str, &[&str])] = &[
    ("apply_patch", &["patch_text", "patchText", "patch"]),
    ("edit_file", &["path"]),
    ("read_file", &["path"]),
    ("web_fetch", &["url"]),
    ("web_search", &["query", "queries"]),
    ("write_file", &["path"]),
];

/// Alias -> canonical tool type mapping (ported from `_TOOL_NAME_MAP`).
pub static TOOL_NAME_MAP: &[(&str, &str)] = &[
    ("api", "api_call"),
    ("api_call", "api_call"),
    ("apply_patch", "apply_patch"),
    ("ask_model", "chat_with_model"),
    ("ask_teacher", "ask_teacher"),
    ("available_models", "list_models"),
    ("background_jobs", "manage_bg_jobs"),
    ("bash", "bash"),
    ("bg_jobs", "manage_bg_jobs"),
    ("cat", "read_file"),
    ("chain", "pipeline"),
    ("chat_model", "chat_with_model"),
    ("chat_with_model", "chat_with_model"),
    ("code", "python"),
    ("command", "bash"),
    ("control", "ui_control"),
    ("create_document", "create_document"),
    ("create_session", "create_session"),
    ("delete_research", "manage_research"),
    ("document", "update_document"),
    ("documents", "manage_documents"),
    ("edit", "edit_document"),
    ("edit_document", "edit_document"),
    ("endpoints", "manage_endpoints"),
    ("execute", "bash"),
    ("fetch", "web_fetch"),
    ("fetch_url", "web_fetch"),
    ("find_chat", "search_chats"),
    ("google_search", "web_search"),
    ("google_search_grounding", "web_search"),
    ("google_search_retrieval", "web_search"),
    ("integration", "api_call"),
    ("list_models", "list_models"),
    ("list_research", "manage_research"),
    ("list_sessions", "list_sessions"),
    ("manage_bg_jobs", "manage_bg_jobs"),
    ("manage_documents", "manage_documents"),
    ("manage_endpoints", "manage_endpoints"),
    ("manage_mcp", "manage_mcp"),
    ("manage_memory", "manage_memory"),
    ("manage_notes", "manage_notes"),
    ("manage_research", "manage_research"),
    ("manage_session", "manage_session"),
    ("manage_settings", "manage_settings"),
    ("manage_skills", "manage_skills"),
    ("manage_tasks", "manage_tasks"),
    ("manage_tokens", "manage_tokens"),
    ("manage_webhooks", "manage_webhooks"),
    ("mcp_servers", "manage_mcp"),
    ("memory", "manage_memory"),
    ("message_session", "send_to_session"),
    ("models", "list_models"),
    ("new_session", "create_session"),
    ("notes", "manage_notes"),
    ("open_research", "manage_research"),
    ("patch", "apply_patch"),
    ("pipeline", "pipeline"),
    ("preferences", "manage_settings"),
    ("python", "python"),
    ("read", "read_file"),
    ("read_file", "read_file"),
    ("read_research", "manage_research"),
    ("review_document", "suggest_document"),
    ("run", "bash"),
    ("save", "write_file"),
    ("schedule", "manage_tasks"),
    ("search", "web_search"),
    ("search_chats", "search_chats"),
    ("search_conversations", "search_chats"),
    ("send_to_session", "send_to_session"),
    ("session_control", "manage_session"),
    ("settings", "manage_settings"),
    ("shell", "bash"),
    ("skill", "manage_skills"),
    ("skills", "manage_skills"),
    ("suggest", "suggest_document"),
    ("suggest_document", "suggest_document"),
    ("tasks", "manage_tasks"),
    ("teacher", "ask_teacher"),
    ("terminal", "bash"),
    ("todo", "manage_notes"),
    ("todo_update", "todowrite"),
    ("todo_write", "todowrite"),
    ("todos", "manage_notes"),
    ("todowrite", "todowrite"),
    ("tokens", "manage_tokens"),
    ("ui", "ui_control"),
    ("ui_control", "ui_control"),
    ("update_document", "update_document"),
    ("web_fetch", "web_fetch"),
    ("web_search", "web_search"),
    ("webfetch", "web_fetch"),
    ("webhooks", "manage_webhooks"),
    ("websearch", "web_search"),
    ("write", "write_file"),
    ("write_file", "write_file"),
];

// ---------------------------------------------------------------------------
// Self-contained JSON reader/writer. This crate has no serde_json dependency;
// the codec below covers exactly the values the native-call converter handles
// and mirrors Python's json.dumps defaults (", "/": " separators, ensure_ascii).
// ---------------------------------------------------------------------------

use std::fmt::Write as _;

pub(crate) mod json {
    use std::fmt::Write as _;

    #[derive(Debug, Clone, PartialEq)]
    pub(crate) enum JsonValue {
        Null,
        Bool(bool),
        Number(String),
        String(String),
        Array(Vec<JsonValue>),
        Object(Vec<(String, JsonValue)>),
    }

    impl JsonValue {
        pub(crate) fn empty_object() -> Self {
            Self::Object(Vec::new())
        }

        pub(crate) fn get(&self, key: &str) -> Option<&Self> {
            match self {
                Self::Object(entries) => entries
                    .iter()
                    .find(|(name, _)| name == key)
                    .map(|(_, value)| value),
                _ => None,
            }
        }

        pub(crate) fn as_str(&self) -> Option<&str> {
            match self {
                Self::String(text) => Some(text),
                _ => None,
            }
        }

        pub(crate) fn as_array(&self) -> Option<&[Self]> {
            match self {
                Self::Array(values) => Some(values),
                _ => None,
            }
        }

        pub(crate) fn is_object(&self) -> bool {
            matches!(self, Self::Object(_))
        }

        pub(crate) fn truthy(&self) -> bool {
            match self {
                Self::Null | Self::Bool(false) => false,
                Self::Bool(true) => true,
                Self::String(text) => !text.is_empty(),
                Self::Number(raw) => raw.parse::<f64>().is_ok_and(|value| value != 0.0),
                Self::Array(values) => !values.is_empty(),
                Self::Object(entries) => !entries.is_empty(),
            }
        }

        /// Python's `str()` of a decoded JSON value, used by the required-arg gate.
        pub(crate) fn py_string(&self) -> String {
            match self {
                Self::Null => "None".to_owned(),
                Self::Bool(value) => {
                    if *value {
                        "True".to_owned()
                    } else {
                        "False".to_owned()
                    }
                }
                Self::Number(raw) | Self::String(raw) => raw.clone(),
                Self::Array(values) => {
                    let body = values.iter().map(Self::py_string).collect::<Vec<_>>();
                    format!("[{}]", body.join(", "))
                }
                Self::Object(entries) => {
                    let body = entries
                        .iter()
                        .map(|(key, value)| format!("'{key}': {}", value.py_string()))
                        .collect::<Vec<_>>();
                    format!("{{{}}}", body.join(", "))
                }
            }
        }

        pub(crate) fn single_string_field(name: &str, value: String) -> Self {
            Self::Object(vec![(name.to_owned(), Self::String(value))])
        }
    }

    pub(crate) fn parse(input: &str) -> Option<JsonValue> {
        let mut reader = Reader { input, pos: 0 };
        reader.whitespace();
        let value = reader.value()?;
        reader.whitespace();
        (reader.pos == input.len()).then_some(value)
    }

    pub(crate) fn to_string(value: &JsonValue, ensure_ascii: bool) -> String {
        let mut out = String::new();
        write_value(value, ensure_ascii, &mut out);
        out
    }

    struct Reader<'a> {
        input: &'a str,
        pos: usize,
    }

    impl Reader<'_> {
        fn whitespace(&mut self) {
            while self
                .input
                .as_bytes()
                .get(self.pos)
                .is_some_and(|byte| matches!(byte, b' ' | b'\t' | b'\n' | b'\r'))
            {
                self.pos += 1;
            }
        }

        fn byte(&self) -> Option<u8> {
            self.input.as_bytes().get(self.pos).copied()
        }

        fn literal(&mut self, token: &str) -> Option<()> {
            if self.input[self.pos..].starts_with(token) {
                self.pos += token.len();
                Some(())
            } else {
                None
            }
        }

        fn value(&mut self) -> Option<JsonValue> {
            match self.byte()? {
                b'{' => self.object(),
                b'[' => self.array(),
                b'"' => self.string().map(JsonValue::String),
                b't' => {
                    self.literal("true")?;
                    Some(JsonValue::Bool(true))
                }
                b'f' => {
                    self.literal("false")?;
                    Some(JsonValue::Bool(false))
                }
                b'n' => {
                    self.literal("null")?;
                    Some(JsonValue::Null)
                }
                b'N' => {
                    self.literal("NaN")?;
                    Some(JsonValue::Number("NaN".to_owned()))
                }
                b'I' => {
                    self.literal("Infinity")?;
                    Some(JsonValue::Number("Infinity".to_owned()))
                }
                b'-' if self.input[self.pos..].starts_with("-Infinity") => {
                    self.literal("-Infinity")?;
                    Some(JsonValue::Number("-Infinity".to_owned()))
                }
                b'-' | b'0'..=b'9' => self.number(),
                _ => None,
            }
        }

        fn object(&mut self) -> Option<JsonValue> {
            self.pos += 1;
            self.whitespace();
            let mut entries = Vec::new();
            if self.byte() == Some(b'}') {
                self.pos += 1;
                return Some(JsonValue::Object(entries));
            }
            loop {
                self.whitespace();
                let key = self.string()?;
                self.whitespace();
                if self.byte() != Some(b':') {
                    return None;
                }
                self.pos += 1;
                self.whitespace();
                let value = self.value()?;
                entries.push((key, value));
                self.whitespace();
                match self.byte()? {
                    b',' => self.pos += 1,
                    b'}' => {
                        self.pos += 1;
                        return Some(JsonValue::Object(entries));
                    }
                    _ => return None,
                }
            }
        }

        fn array(&mut self) -> Option<JsonValue> {
            self.pos += 1;
            self.whitespace();
            let mut values = Vec::new();
            if self.byte() == Some(b']') {
                self.pos += 1;
                return Some(JsonValue::Array(values));
            }
            loop {
                self.whitespace();
                values.push(self.value()?);
                self.whitespace();
                match self.byte()? {
                    b',' => self.pos += 1,
                    b']' => {
                        self.pos += 1;
                        return Some(JsonValue::Array(values));
                    }
                    _ => return None,
                }
            }
        }

        fn number(&mut self) -> Option<JsonValue> {
            let start = self.pos;
            while self
                .byte()
                .is_some_and(|byte| matches!(byte, b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9'))
            {
                self.pos += 1;
            }
            let raw = &self.input[start..self.pos];
            if raw.is_empty()
                || raw.starts_with('+')
                || (raw.starts_with('0') && raw.len() > 1 && raw.as_bytes()[1].is_ascii_digit())
            {
                return None;
            }
            raw.parse::<f64>().ok()?;
            Some(JsonValue::Number(raw.to_owned()))
        }

        fn string(&mut self) -> Option<String> {
            if self.byte() != Some(b'"') {
                return None;
            }
            self.pos += 1;
            let mut out = String::new();
            loop {
                match self.byte()? {
                    b'"' => {
                        self.pos += 1;
                        return Some(out);
                    }
                    b'\\' => {
                        self.pos += 1;
                        self.escape(&mut out)?;
                    }
                    0x00..=0x1F => return None,
                    _ => {
                        let ch = self.input[self.pos..].chars().next()?;
                        out.push(ch);
                        self.pos += ch.len_utf8();
                    }
                }
            }
        }

        fn escape(&mut self, out: &mut String) -> Option<()> {
            let escaped = self.byte()?;
            self.pos += 1;
            match escaped {
                b'"' => out.push('"'),
                b'\\' => out.push('\\'),
                b'/' => out.push('/'),
                b'b' => out.push('\u{0008}'),
                b'f' => out.push('\u{000C}'),
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                b'u' => {
                    let code = self.hex4()?;
                    let scalar = if (0xD800..=0xDBFF).contains(&code) {
                        if self.input[self.pos..].starts_with("\\u") {
                            self.pos += 2;
                            let low = self.hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return None;
                            }
                            0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00)
                        } else {
                            return None;
                        }
                    } else {
                        code
                    };
                    out.push(char::from_u32(scalar)?);
                }
                _ => return None,
            }
            Some(())
        }

        fn hex4(&mut self) -> Option<u32> {
            let end = self.pos.checked_add(4)?;
            let slice = self.input.get(self.pos..end)?;
            if !slice.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return None;
            }
            self.pos = end;
            u32::from_str_radix(slice, 16).ok()
        }
    }

    fn write_value(value: &JsonValue, ensure_ascii: bool, out: &mut String) {
        match value {
            JsonValue::Null => out.push_str("null"),
            JsonValue::Bool(true) => out.push_str("true"),
            JsonValue::Bool(false) => out.push_str("false"),
            JsonValue::Number(raw) => out.push_str(raw),
            JsonValue::String(text) => write_string(text, ensure_ascii, out),
            JsonValue::Array(values) => {
                out.push('[');
                for (index, item) in values.iter().enumerate() {
                    if index > 0 {
                        out.push_str(", ");
                    }
                    write_value(item, ensure_ascii, out);
                }
                out.push(']');
            }
            JsonValue::Object(entries) => {
                out.push('{');
                for (index, (key, value)) in entries.iter().enumerate() {
                    if index > 0 {
                        out.push_str(", ");
                    }
                    write_string(key, ensure_ascii, out);
                    out.push_str(": ");
                    write_value(value, ensure_ascii, out);
                }
                out.push('}');
            }
        }
    }

    fn write_string(text: &str, ensure_ascii: bool, out: &mut String) {
        out.push('"');
        for ch in text.chars() {
            match ch {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\u{0008}' => out.push_str("\\b"),
                '\u{000C}' => out.push_str("\\f"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                other if other <= '\u{001F}' => {
                    let _ = write!(out, "\\u{:04x}", u32::from(other));
                }
                other if ensure_ascii && other.is_ascii() => out.push(other),
                other if ensure_ascii && (other as u32) <= 0xFFFF => {
                    let _ = write!(out, "\\u{:04x}", u32::from(other));
                }
                other if ensure_ascii => {
                    let code = u32::from(other) - 0x10000;
                    let high = 0xD800 + (code >> 10);
                    let low = 0xDC00 + (code & 0x3FF);
                    let _ = write!(out, "\\u{high:04x}\\u{low:04x}");
                }
                other => out.push(other),
            }
        }
        out.push('"');
    }
}

use json::JsonValue;

// ---------------------------------------------------------------------------
// Static-data lookups.
// ---------------------------------------------------------------------------

/// A tool block: the canonical tool type and the text/JSON content it executes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolBlock {
    /// The (possibly aliased and namespaced) tool type to dispatch.
    pub tool_type: String,
    /// The tool's argument payload, already shaped for its parser.
    pub content: String,
}

impl ToolBlock {
    /// Build a tool block from owned parts.
    #[must_use]
    pub fn new(tool_type: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            tool_type: tool_type.into(),
            content: content.into(),
        }
    }
}

/// Resolve a model-supplied tool name to the canonical native tool type.
#[must_use]
pub fn map_tool_name(name: &str) -> &str {
    TOOL_NAME_MAP
        .iter()
        .find(|(alias, _)| *alias == name)
        .map_or(name, |(_, canonical)| *canonical)
}

/// Whether `name` is a tool type the execution pipeline recognises.
#[must_use]
pub fn is_known_tool_type(name: &str) -> bool {
    TOOL_TAGS.contains(&name)
}

/// Alternative argument keys that must contain a non-empty value for `tool_type`.
#[must_use]
pub fn required_native_args(tool_type: &str) -> Option<&'static [&'static str]> {
    REQUIRED_NATIVE_TOOL_ARGS
        .iter()
        .find(|(name, _)| *name == tool_type)
        .map(|(_, keys)| *keys)
}

/// Whether `name` is one of the built-in email tools (shared with `policy`).
fn is_builtin_email_tool(name: &str) -> bool {
    crate::policy::email_tool_policy_names(name).len() == 2
}

// ---------------------------------------------------------------------------
// Loose-JSON repair (ported from `_decode_loose_json_string` and
// `_repair_document_function_args`).
// ---------------------------------------------------------------------------

/// Decode common JSON string escapes without requiring inner quotes to be escaped.
#[must_use]
pub fn decode_loose_json_string(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    let mut out = String::with_capacity(chars.len());
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if ch != '\\' || index + 1 >= chars.len() {
            out.push(ch);
            index += 1;
            continue;
        }
        let next = chars[index + 1];
        match next {
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'b' => out.push('\u{0008}'),
            'f' => out.push('\u{000C}'),
            '"' | '\\' | '/' => out.push(next),
            'u' if index + 5 < chars.len() => {
                let digits: String = chars[index + 2..index + 6].iter().collect();
                if let Some(code) = u32::from_str_radix(&digits, 16).ok()
                    && let Some(decoded) = char::from_u32(code)
                {
                    out.push(decoded);
                    index += 4;
                } else {
                    out.push('\\');
                    out.push(next);
                }
            }
            _ => {
                out.push('\\');
                out.push(next);
            }
        }
        index += 2;
    }
    out
}

/// The object produced by repairing a malformed document function call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepairedDocumentArgs {
    /// The salvaged document text.
    pub content: String,
}

/// Salvage a malformed `update_document` call whose document text held raw quotes.
#[must_use]
pub fn repair_document_function_args(
    tool_type: &str,
    arguments: &str,
) -> Option<RepairedDocumentArgs> {
    if tool_type != "update_document" {
        return None;
    }
    let raw = arguments.trim();
    if !raw.starts_with('{') || !raw.ends_with('}') {
        return None;
    }
    for key in ["content", "conten"] {
        let marker = format!("\"{key}\"");
        let Some(key_pos) = raw.find(&marker) else {
            continue;
        };
        // Python: `raw.find(":", key_pos + len(marker))`.
        let Some(colon_pos) = raw[key_pos + marker.len()..]
            .find(':')
            .map(|offset| key_pos + marker.len() + offset)
        else {
            continue;
        };
        let Some(relative_quote) = raw[colon_pos + 1..].find('"') else {
            continue;
        };
        let first_quote = colon_pos + 1 + relative_quote;
        let Some(close_brace) = raw.rfind('}') else {
            continue;
        };
        let Some(last_quote) = raw[first_quote + 1..close_brace].rfind('"') else {
            continue;
        };
        let last_quote = first_quote + 1 + last_quote;
        if last_quote <= first_quote {
            continue;
        }
        let content = decode_loose_json_string(&raw[first_quote + 1..last_quote]);
        return Some(RepairedDocumentArgs { content });
    }
    None
}

// ---------------------------------------------------------------------------
// function_call_to_tool_block (ported from Python).
// ---------------------------------------------------------------------------

/// Convert a native function call into a [`ToolBlock`] for the execution pipeline.
///
/// Returns `None` when the call cannot be safely interpreted: malformed JSON
/// that cannot be repaired, a non-object call for an email tool, empty required
/// arguments, or an unknown tool type.
#[must_use]
pub fn function_call_to_tool_block(name: &str, arguments: &str) -> Option<ToolBlock> {
    let tool_type = map_tool_name(name);
    let parsed = if arguments.trim().is_empty() {
        JsonValue::empty_object()
    } else {
        match json::parse(arguments) {
            Some(value) => value,
            None => JsonValue::single_string_field(
                "content",
                repair_document_function_args(tool_type, arguments)?.content,
            ),
        }
    };

    // Some models emit valid JSON that is not an object. Keep the legacy
    // empty-object coercion for most tools, but fail closed for email tools:
    // a malformed call must not reach the default mailbox.
    let args = if parsed.is_object() {
        parsed
    } else if tool_type.starts_with("mcp__email__") || is_builtin_email_tool(name) {
        return None;
    } else {
        JsonValue::empty_object()
    };

    if let Some(keys) = required_native_args(tool_type)
        && !keys
            .iter()
            .any(|key| args.get(key).is_some_and(nonempty_argument))
    {
        return None;
    }

    if tool_type.starts_with("mcp__") {
        return Some(ToolBlock::new(tool_type, json::to_string(&args, true)));
    }
    if is_builtin_email_tool(name) {
        return Some(ToolBlock::new(
            format!("mcp__email__{name}"),
            json::to_string(&args, true),
        ));
    }
    if !is_known_tool_type(tool_type) {
        return None;
    }

    Some(ToolBlock::new(tool_type, content_for(tool_type, &args)))
}

/// Python's `str(args.get(key) or "").strip()` non-emptiness check.
fn nonempty_argument(value: &JsonValue) -> bool {
    value.truthy() && !value.py_string().trim().is_empty()
}

fn str_arg<'a>(args: &'a JsonValue, key: &str) -> &'a str {
    args.get(key)
        .and_then(JsonValue::as_str)
        .unwrap_or_default()
}

fn str_arg_or<'a>(args: &'a JsonValue, key: &str, default: &'a str) -> &'a str {
    args.get(key).and_then(JsonValue::as_str).unwrap_or(default)
}

fn first_truthy_str<'a>(args: &'a JsonValue, keys: &[&str]) -> &'a str {
    keys.iter()
        .filter_map(|key| args.get(key))
        .find(|value| nonempty_argument(value))
        .and_then(JsonValue::as_str)
        .unwrap_or_default()
}

fn dump(args: &JsonValue) -> String {
    json::to_string(args, true)
}

/// Shape structured function arguments back into each tool's text format.
fn content_for(tool_type: &str, args: &JsonValue) -> String {
    match tool_type {
        "bash" => str_arg(args, "command").to_owned(),
        "python" => str_arg(args, "code").to_owned(),
        "web_search" => {
            let queries = args.get("queries");
            let mut content = queries
                .and_then(JsonValue::as_array)
                .and_then(|values| values.first())
                .map_or_else(
                    || {
                        if queries.is_some_and(JsonValue::truthy) {
                            queries.map_or_else(String::new, JsonValue::py_string)
                        } else {
                            str_arg(args, "query").to_owned()
                        }
                    },
                    JsonValue::py_string,
                );
            let time_filter = str_arg(args, "time_filter");
            if !content.is_empty() && matches!(time_filter, "day" | "week" | "month" | "year") {
                let payload = JsonValue::Object(vec![
                    ("query".to_owned(), JsonValue::String(content.clone())),
                    (
                        "time_filter".to_owned(),
                        JsonValue::String(time_filter.to_owned()),
                    ),
                ]);
                content = dump(&payload);
            }
            content
        }
        "read_file" => {
            if args.get("offset").is_some_and(JsonValue::truthy)
                || args.get("limit").is_some_and(JsonValue::truthy)
            {
                dump(args)
            } else {
                str_arg(args, "path").to_owned()
            }
        }
        "get_workspace" => String::new(),
        "write_file" => {
            let body = str_arg(args, "content");
            if body.trim().is_empty() {
                dump(args)
            } else {
                format!("{}\n{body}", str_arg(args, "path"))
            }
        }
        "apply_patch" => first_truthy_str(args, &["patch_text", "patchText", "patch"]).to_owned(),
        "create_document" => {
            let mut parts = vec![str_arg_or(args, "title", "Untitled")];
            if args.get("language").is_some_and(nonempty_argument) {
                parts.push(str_arg(args, "language"));
            }
            parts.push(str_arg(args, "content"));
            parts.join("\n")
        }
        "edit_document" => blocks_for(args, "edits", "FIND", "REPLACE", None),
        "suggest_document" => blocks_for(args, "suggestions", "FIND", "SUGGEST", Some("REASON")),
        "update_document" => str_arg(args, "content").to_owned(),
        "search_chats" => str_arg(args, "query").to_owned(),
        "chat_with_model" => format!("{}\n{}", str_arg(args, "model"), str_arg(args, "message")),
        "create_session" => format!(
            "{}\n{}",
            str_arg_or(args, "name", "Untitled"),
            str_arg(args, "model")
        ),
        "list_sessions" | "list_models" => str_arg(args, "filter").to_owned(),
        "send_to_session" => format!(
            "{}\n{}",
            str_arg(args, "session_id"),
            str_arg(args, "message")
        ),
        "pipeline" => {
            let steps = args
                .get("steps")
                .filter(|value| value.truthy())
                .cloned()
                .unwrap_or(JsonValue::Array(Vec::new()));
            dump(&JsonValue::Object(vec![("steps".to_owned(), steps)]))
        }
        "manage_session" => manage_session_content(args),
        "manage_memory" => manage_memory_content(args),
        "ui_control" => ui_control_content(args),
        "ask_teacher" => format!(
            "{}\n{}",
            str_arg_or(args, "model", "auto"),
            str_arg(args, "problem")
        ),
        "ask_user" => json::to_string(args, false),
        // grep/glob/ls, edit_file, todowrite and the manage_* family all take
        // the Python `else` branch: re-serialise the structured arguments.
        _ => dump(args),
    }
}

fn blocks_for(
    args: &JsonValue,
    list_key: &str,
    find_label: &str,
    replace_label: &str,
    reason_label: Option<&str>,
) -> String {
    let empty = Vec::new();
    args.get(list_key)
        .and_then(JsonValue::as_array)
        .unwrap_or(&empty)
        .iter()
        .filter(|item| item.is_object())
        .map(|item| {
            let mut block = format!(
                "<<<{find_label}>>>\n{}\n<<<{replace_label}>>>\n{}",
                str_arg(item, "find"),
                str_arg(item, "replace")
            );
            if let Some(label) = reason_label {
                let _ = write!(block, "\n<<<{label}>>>\n{}", str_arg(item, "reason"));
            }
            block.push_str("\n<<<END>>>");
            block
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn manage_session_content(args: &JsonValue) -> String {
    let action = str_arg(args, "action");
    let value = str_arg(args, "value");
    if action == "list" {
        let keyword = first_truthy_str(args, &["session_id", "keyword"]);
        let keyword = if keyword.is_empty() { value } else { keyword };
        if keyword.is_empty() || keyword.eq_ignore_ascii_case("current") {
            "list".to_owned()
        } else {
            format!("list\n{keyword}")
        }
    } else {
        let session_id = first_truthy_str(args, &["session_id"]);
        let session_id = if session_id.is_empty() {
            "current"
        } else {
            session_id
        };
        let mut content = format!("{action}\n{session_id}");
        if !value.is_empty() {
            let _ = write!(content, "\n{value}");
        }
        content
    }
}

fn manage_memory_content(args: &JsonValue) -> String {
    let action = str_arg(args, "action");
    match action {
        "add" => {
            let mut text = first_truthy_str(args, &["text", "value", "content"]);
            let key = first_truthy_str(args, &["key"]);
            if text.is_empty() {
                text = key;
            }
            let mut content = format!("add\n{text}");
            let category = first_truthy_str(args, &["category"]);
            if !category.is_empty() {
                let _ = write!(content, "\n{category}");
            } else if !key.is_empty() {
                let _ = write!(content, "\n{key}");
            }
            content
        }
        "edit" => format!(
            "edit\n{}\n{}",
            str_arg(args, "memory_id"),
            str_arg(args, "text")
        ),
        "delete" => format!("delete\n{}", str_arg(args, "memory_id")),
        "search" => format!(
            "search\n{}",
            first_truthy_str(args, &["text", "tex", "query"])
        ),
        "list" => {
            let mut content = "list".to_owned();
            let category = first_truthy_str(args, &["category"]);
            if !category.is_empty() {
                let _ = write!(content, "\n{category}");
            }
            content
        }
        _ => action.to_owned(),
    }
}

fn ui_control_content(args: &JsonValue) -> String {
    let action = str_arg(args, "action");
    let name = str_arg(args, "name");
    let value = str_arg(args, "value");
    match action {
        "toggle" => format!("toggle {name} {value}"),
        "open_panel" => {
            let target = if name.is_empty() { value } else { name };
            format!("open_panel {target}")
        }
        "open_email_reply" => {
            let uid = first_truthy_str(args, &["uid"]);
            let uid = if uid.is_empty() { name } else { uid };
            let folder = first_truthy_str(args, &["folder", "value"]);
            let folder = if folder.is_empty() { "INBOX" } else { folder };
            let mode = first_truthy_str(args, &["mode"]);
            let mode = if mode.is_empty() { "reply" } else { mode };
            let mut content = format!("open_email_reply {uid} {folder} {mode}");
            let body = first_truthy_str(args, &["body", "extra", "content"]);
            if !body.is_empty() {
                let _ = write!(content, " {body}");
            }
            content
        }
        "set_mode" | "switch_model" | "set_theme" => {
            let target = if value.is_empty() { name } else { value };
            format!("{action} {target}")
        }
        "create_theme" => create_theme_content(args, name, value),
        _ => action.to_owned(),
    }
}

fn create_theme_content(args: &JsonValue, name: &str, value: &str) -> String {
    let theme_name = if name.is_empty() {
        if value.is_empty() { "custom" } else { value }
    } else {
        name
    };
    let color = |key: &str, default: &str| -> String {
        args.get("colors")
            .and_then(|colors| colors.get(key))
            .and_then(JsonValue::as_str)
            .unwrap_or(default)
            .to_owned()
    };
    let mut content = format!(
        "create_theme {theme_name} {} {} {} {} {}",
        color("bg", "#282c34"),
        color("fg", "#9cdef2"),
        color("panel", "#111111"),
        color("border", "#355a66"),
        color("accent", "#e06c75")
    );
    for key in [
        "userBubbleBg",
        "aiBubbleBg",
        "bubbleBorder",
        "sidebarBg",
        "sectionAccent",
        "brandColor",
        "inputBg",
        "inputBorder",
        "sendBtnBg",
        "sendBtnHover",
        "codeBg",
        "codeFg",
        "toggleBg",
        "toggleActive",
        "accentPrimary",
        "accentError",
    ] {
        let override_value = color(key, "");
        if !override_value.is_empty() {
            let _ = write!(content, " {key}={override_value}");
        }
    }
    content
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_table_has_all_native_tools() {
        assert_eq!(FUNCTION_TOOL_SCHEMAS.len(), 71);
        let names: std::collections::BTreeSet<_> = FUNCTION_TOOL_SCHEMAS
            .iter()
            .map(|schema| schema.name)
            .collect();
        assert_eq!(names.len(), 71);
        // T1809: generate_image stays a fenced tag only, never a native
        // function schema. Its Rust backend is absent, so advertising it as a
        // callable tool would present a stub as working (N2).
        assert!(!names.contains("generate_image"));
        assert!(TOOL_TAGS.contains(&"generate_image"));
        assert_eq!(TOOL_TAGS.len(), 77);
        assert_eq!(TOOL_NAME_MAP.len(), 96);
    }

    #[test]
    fn static_schemas_carry_names_and_required_fields() {
        let cases: &[(&str, &[&str])] = &[
            ("bash", &["command"]),
            ("python", &["code"]),
            ("web_search", &["query"]),
            ("web_fetch", &["url"]),
            ("read_file", &["path"]),
            ("write_file", &["path", "content"]),
            ("edit_file", &["path", "old_string", "new_string"]),
            ("apply_patch", &["patch_text"]),
            ("ls", &[]),
            ("get_workspace", &[]),
        ];
        for (name, required) in cases {
            let schema = FUNCTION_TOOL_SCHEMAS
                .iter()
                .find(|schema| schema.name == *name)
                .expect("schema table contains every case name");
            assert_eq!(schema.required, *required, "{name}");
            assert_ne!(schema.description.len(), 0, "{name}");
            let params = json::parse(schema.parameters_json)
                .expect("generated parameters_json is valid JSON");
            assert_eq!(
                params.get("type").and_then(JsonValue::as_str),
                Some("object")
            );
        }
    }

    #[test]
    fn loose_json_decoder_handles_source_edge_cases() {
        let cases: &[(&str, &str)] = &[
            ("plain", "plain"),
            (r"a\nb\tc", "a\nb\tc"),
            (r#"he said \"hi\""#, "he said \"hi\""),
            (r"path\\file", "path\\file"),
            (r"\u0041\u00e9", "Aé"),
            (r"unknown\qz", "unknown\\qz"),
            (r"slash\/here", "slash/here"),
            (r"bad\u12", "bad\\u12"),
        ];
        for (input, expected) in cases {
            assert_eq!(decode_loose_json_string(input), *expected, "{input}");
        }
    }

    #[test]
    fn document_arg_repair_is_scoped_to_update_document() {
        let repaired = repair_document_function_args(
            "update_document",
            r#"{"content": "raw \"quote\" text"}"#,
        );
        assert_eq!(
            repaired,
            Some(RepairedDocumentArgs {
                content: "raw \"quote\" text".to_owned()
            })
        );
        let misspelled =
            repair_document_function_args("update_document", r#"{"conten":"no inner quote here"}"#);
        assert_eq!(
            misspelled,
            Some(RepairedDocumentArgs {
                content: "no inner quote here".to_owned()
            })
        );
        for (tool, args) in [
            ("edit_document", r#"{"content": "x"}"#),
            ("update_document", "not braces"),
            ("update_document", r#"{"content": 5}"#),
        ] {
            assert_eq!(repair_document_function_args(tool, args), None, "{args}");
        }
    }

    /// Oracle-derived cases: each expected value was produced by executing the
    /// real Python `function_call_to_tool_block` from `tool_schemas.py`.
    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "one table row per recorded Python oracle case"
    )]
    fn function_call_conversion_matches_python_oracle() {
        type OracleCase<'a> = (&'a str, &'a str, Option<(&'a str, &'a str)>);
        let cases: &[OracleCase<'_>] = &[
            ("bash", r#"{"command":"ls -la"}"#, Some(("bash", "ls -la"))),
            (
                "python",
                r#"{"code":"print(1)"}"#,
                Some(("python", "print(1)")),
            ),
            (
                "web_search",
                r#"{"query":"rust news"}"#,
                Some(("web_search", "rust news")),
            ),
            (
                "web_search",
                r#"{"queries":["first","second"]}"#,
                Some(("web_search", "first")),
            ),
            (
                "web_search",
                r#"{"query":"weather","time_filter":"day"}"#,
                Some((
                    "web_search",
                    r#"{"query": "weather", "time_filter": "day"}"#,
                )),
            ),
            ("web_search", r#"{"query":"   "}"#, None),
            ("web_fetch", "{}", None),
            (
                "read_file",
                r#"{"path":"/tmp/a.txt"}"#,
                Some(("read_file", "/tmp/a.txt")),
            ),
            (
                "read_file",
                r#"{"path":"/tmp/a.txt","offset":10,"limit":5}"#,
                Some((
                    "read_file",
                    r#"{"path": "/tmp/a.txt", "offset": 10, "limit": 5}"#,
                )),
            ),
            ("get_workspace", "{}", Some(("get_workspace", ""))),
            (
                "write_file",
                r#"{"path":"/tmp/a.txt","content":"hello\nworld"}"#,
                Some(("write_file", "/tmp/a.txt\nhello\nworld")),
            ),
            (
                "write_file",
                r#"{"path":"/tmp/a.txt","content":"  "}"#,
                Some(("write_file", r#"{"path": "/tmp/a.txt", "content": "  "}"#)),
            ),
            (
                "edit_file",
                r#"{"path":"a","old_string":"x","new_string":"y"}"#,
                Some((
                    "edit_file",
                    r#"{"path": "a", "old_string": "x", "new_string": "y"}"#,
                )),
            ),
            (
                "apply_patch",
                r#"{"patchText":"*** Begin Patch"}"#,
                Some(("apply_patch", "*** Begin Patch")),
            ),
            (
                "create_document",
                r#"{"title":"Doc","language":"rust","content":"body"}"#,
                Some(("create_document", "Doc\nrust\nbody")),
            ),
            (
                "edit_document",
                r#"{"edits":[{"find":"a","replace":"b"},{"find":"c","replace":"d"}]}"#,
                Some((
                    "edit_document",
                    "<<<FIND>>>\na\n<<<REPLACE>>>\nb\n<<<END>>>\n<<<FIND>>>\nc\n<<<REPLACE>>>\nd\n<<<END>>>",
                )),
            ),
            (
                "suggest_document",
                r#"{"suggestions":[{"find":"a","replace":"b","reason":"typo"}]}"#,
                Some((
                    "suggest_document",
                    "<<<FIND>>>\na\n<<<SUGGEST>>>\nb\n<<<REASON>>>\ntypo\n<<<END>>>",
                )),
            ),
            (
                "update_document",
                r#"{"content":"new text"}"#,
                Some(("update_document", "new text")),
            ),
            (
                "document",
                r#"{"conten":"broken \"quoted\" text  here"}"#,
                Some(("update_document", "")),
            ),
            (
                "update_document",
                r#"{"content": "has \"inner\" quotes and \n newline"}"#,
                Some(("update_document", "has \"inner\" quotes and \n newline")),
            ),
            (
                "chat_with_model",
                r#"{"model":"gpt","message":"hi"}"#,
                Some(("chat_with_model", "gpt\nhi")),
            ),
            (
                "manage_session",
                r#"{"action":"list","session_id":"current"}"#,
                Some(("manage_session", "list")),
            ),
            (
                "manage_session",
                r#"{"action":"list","keyword":"foo"}"#,
                Some(("manage_session", "list\nfoo")),
            ),
            (
                "manage_memory",
                r#"{"action":"add","text":"remember","category":"work"}"#,
                Some(("manage_memory", "add\nremember\nwork")),
            ),
            (
                "ui_control",
                r##"{"action":"create_theme","name":"dark","colors":{"bg":"#000","codeBg":"#111"}}"##,
                Some((
                    "ui_control",
                    "create_theme dark #000 #9cdef2 #111111 #355a66 #e06c75 codeBg=#111",
                )),
            ),
            (
                "ask_user",
                r#"{"question":"¿qué?","options":["sí","no"]}"#,
                Some((
                    "ask_user",
                    r#"{"question": "¿qué?", "options": ["sí", "no"]}"#,
                )),
            ),
            ("bash", r#"["ls -la"]"#, Some(("bash", ""))),
            ("ls", r#"["ignored"]"#, Some(("ls", "{}"))),
            ("read_email", r#"["ignored"]"#, None),
            (
                "read_email",
                r#"{"message_id": 5}"#,
                Some(("mcp__email__read_email", r#"{"message_id": 5}"#)),
            ),
            (
                "mcp__server__tool",
                r#"{"x":1}"#,
                Some(("mcp__server__tool", r#"{"x": 1}"#)),
            ),
            (
                "send_email",
                r#"{"to":"a@b","body":"x"}"#,
                Some(("mcp__email__send_email", r#"{"to": "a@b", "body": "x"}"#)),
            ),
            ("unknown_tool", r#"{"a":1}"#, None),
            (
                "shell",
                r#"{"command":"echo hi"}"#,
                Some(("bash", "echo hi")),
            ),
            ("ls", "", Some(("ls", "{}"))),
            ("bash", "", Some(("bash", ""))),
            ("web_search", "not json", None),
            (
                "update_document",
                r#"{"content": "a \u0041 b \t c"}"#,
                Some(("update_document", "a A b \t c")),
            ),
            (
                "pipeline",
                r#"{"steps":[{"tool":"ls"}]}"#,
                Some(("pipeline", r#"{"steps": [{"tool": "ls"}]}"#)),
            ),
        ];
        for (name, arguments, expected) in cases {
            let actual = function_call_to_tool_block(name, arguments);
            let actual = actual
                .as_ref()
                .map(|block| (block.tool_type.as_str(), block.content.as_str()));
            assert_eq!(actual, *expected, "name={name} arguments={arguments}");
        }
    }

    #[test]
    fn malformed_document_call_is_repaired_instead_of_rejected() {
        // Raw, unescaped inner quotes make the surrounding JSON invalid; the
        // repair path must still salvage the document text.
        let block =
            function_call_to_tool_block("update_document", r#"{"content": "raw "inner" quotes"}"#);
        assert_eq!(
            block,
            Some(ToolBlock::new("update_document", "raw \"inner\" quotes"))
        );
    }
}
