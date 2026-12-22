# Tool disclosure — staged MCP surface (specs on demand)

This launch mounts one MCP server: **trilium** (memory/notes backend).
Its tools are xd:// devices: full docs and JSON schemas are NOT in this
context. Built-in tools are documented inline by the harness.

## Protocol — before first use of any tool below

1. Fetch full docs: `read xd://mcp__trilium_<tool>` (e.g.
   `read xd://mcp__trilium_search_notes`).
2. Call the tool: `write xd://mcp__trilium_<tool>` with its JSON
   arguments — the same path serves docs and dispatch.
3. An unknown name fails `device not found` — recoverable; re-read this
   list. Never guess a schema: fetch it.

## Staged tools (name — one-line purpose)

- `mcp__trilium_append_to_note` — append Markdown to the end of a note.
- `mcp__trilium_clone_note` — clone a note to an additional parent.
- `mcp__trilium_create_note` — create a new note (text/code/file).
- `mcp__trilium_delete_attribute` — remove an attribute from a note by ID.
- `mcp__trilium_delete_note` — soft-delete a note and its branches.
- `mcp__trilium_edit_note_content` — targeted snippet replacement in a note.
- `mcp__trilium_get_attachment` — attachment metadata by ID.
- `mcp__trilium_get_attachment_content` — read an attachment's text content.
- `mcp__trilium_get_attribute` — one attribute by ID.
- `mcp__trilium_get_attributes` — all labels and relations of a note.
- `mcp__trilium_get_child_notes` — immediate children of a note.
- `mcp__trilium_get_help_toc` — table of contents of the user guide.
- `mcp__trilium_get_note` — note metadata: title, type, dates, parents.
- `mcp__trilium_get_note_content` — full note content as Markdown.
- `mcp__trilium_get_subtree` — nested subtree of a note, levels deep.
- `mcp__trilium_load_skill` — load a skill for specialized instructions.
- `mcp__trilium_move_note` — move a note to a new parent.
- `mcp__trilium_rename_note` — change a note's title.
- `mcp__trilium_search_help` — search the built-in user guide.
- `mcp__trilium_search_icons` — search icon packs by keyword.
- `mcp__trilium_search_notes` — search notes (syntax, filters, order).
- `mcp__trilium_set_attribute` — add or update a note attribute.
- `mcp__trilium_set_note_content` — replace a note's entire content.
