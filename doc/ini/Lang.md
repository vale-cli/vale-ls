```ini
StylesPath = styles
Lang = de

[docs/fr/*.md]
Lang = fr
```

`Lang` names the language a file is written in, as a BCP 47 tag. It applies
at the top level, in `[*]`, or per section; without it, every file is
English. French (`fr`), German (`de`), and Spanish (`es`) have a sentence
segmenter, a tokenizer, and a part-of-speech model, which `vale sync`
downloads into `config/models/<lang>`. A region tag such as `de-AT` uses its
base language's model.

Sentence scopes, `metric`, and `sequence` rules (with `upos`) then read the
language correctly, and `$sentence` capitalization keeps what the language
capitalizes. `Vale.Spelling` reads the language's dictionary from
`config/dictionaries` when one is there, and otherwise skips the file with a
warning; `$title` capitalization and `readability` are English and skip it.

Requires Vale 3.27.0 or later.
