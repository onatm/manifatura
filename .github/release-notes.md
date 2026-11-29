# Release notes template

Changes go into `CHANGELOG.md` under `## Unreleased` as they land, in the shape below. At release, `## Unreleased` becomes `## <version>`, and that section, without its heading, is the GitHub release's notes.

```markdown
## Unreleased

### manifatura

#### Breaking

- `manifatura::old` is now `manifatura::new`, and the feature `old` is now `new`.

#### Changes

- New features: `name`, …

### manifatura-<crate>

#### Breaking

- `Type` is `#[non_exhaustive]`: build one with `Type::new(…)`.

#### Changes

- New, as `manifatura::<crate>` behind the `<crate>` feature (off by default): what it does.
- `Type::method`, what it is for.
```

Rules:

- One `### <crate>` per crate that changed, by its package name: `manifatura` (the facade) first, then the others in alphabetical order. Leave out crates with no changes.
- `#### Breaking` comes first, and only when the crate has breaking changes; then `#### Changes`. A crate with no breaking changes lists its changes straight under its name, without `#### Changes`.
- A breaking entry says what to change in code that uses it (`..` in patterns, `Type::new` in place of a literal, the new name).
- One entry per change, naming things as the code does, in backticks: types, functions, features. Say what it does for someone using the crate, not how it is built.
- A change that touches several crates is listed under each, saying what it means for that crate.
- A new crate's first entry starts `New, as manifatura::<module> behind the <feature> feature`, and says whether the feature is on by default.
