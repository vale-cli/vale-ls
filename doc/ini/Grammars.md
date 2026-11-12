```ini
StylesPath = styles
Grammars = go, python
```

`Grammars` names the tree-sitter grammars `vale sync` installs for reading
source code, as WebAssembly modules under `config/grammars`. `ALL` installs
every grammar, about 13 MB, and `NONE` installs none.

Without the key, the sections decide: a `[*.go]` section installs the Go
grammar. Until a grammar is installed, a code file's comments are read by
their delimiters, with a warning saying what to add.

Requires Vale 3.27.0 or later.
