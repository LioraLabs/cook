# cook-lsp

`cook-lsp` answers an editor's questions about Cookfiles over the language
server protocol. `cook lsp` runs it on stdin/stdout.

## How it does that well

- **The reference lexer decides what a name is.** Declarations, deps and
  chore params come from `cook_lang::lexer::tokenize`, and errors from
  `cook_lang::parse`, so the editor and `cook` cannot disagree about whether a
  line is a recipe header. The lexer reports lines, not columns; this crate
  only *locates* each name the lexer returned on its line's text
  (`index::locate`). Locating never classifies.
- **A half-typed line does not blind the rest of the file.** The lexer stops at
  its first error but holds no state across lines, so a file that fails to lex
  is re-lexed line by line and only the broken lines drop out of the index.
  The diagnostic still comes from the whole-file parse.
- **It resolves only what it can see, and says nothing about the rest.** Names
  resolve through the `import` graph with cook's prefixes (`web.site`, the
  shortest alias chain for a diamond, as CS-0147 has it). Names that exist only
  after register-phase Lua runs (`cook_pnpm.task` minting `pnpm:ui:build`) come
  from a `Registry` the caller supplies. An unknown dep is reported only once
  that registry has answered for the file, so a module recipe is never flagged
  for being invisible to the lexer.
- **Registration stays out of this process.** The `Registry` is a closure;
  `cook-cli` implements it by running `cook menu --output json` as a child.
  Register-phase Lua can print, and stdout here is the protocol stream.
- **No protocol framework.** The base protocol is `Content-Length` framing
  plus `serde_json` (`rpc.rs`), and each handler is a function from `State`
  and params to JSON (`server.rs`), testable without a client.

## What it does not do

It does not lex shell or Lua bodies: tree-sitter-cook highlights those, and its
`$<...>` placeholders are found with `cook_contracts::sigil::scan`, the scanner
every phase shares. It edits nothing (no rename, no formatting), and it never
runs a recipe.
