<!--
^ Please include a clear and concise description of the aim of your Pull Request above this line ^

If your pull request fixes an open issue or bug, link it above with
`Fixes #<issue number>` so it is closed automatically when merged.
-->

<!--markdownlint-disable MD041-->

## Sanity Checking

<!--
Please check all that apply. This section is not a hard requirement, but
checklists with more checked items are faster to review and merge.

If your pull request includes any change or unexpected behaviour not covered
below, please describe it above.
-->

[contribution guidelines]: https://github.com/NotAShelf/watt/blob/main/README.md#contributing
[changelog]: https://github.com/NotAShelf/watt/blob/main/CHANGELOG.md

- [ ] I have read and understood the [contribution guidelines]
- [ ] I have updated the [changelog] as per my changes
- [ ] I have tested and self-reviewed my code
- [ ] I have disclosed any AI/LLM usage in the PR description above (including
      which tools were used and what they generated or assisted with, or stated
      that none was used)
- Style and consistency
  - [ ] I ran **`cargo fmt`** to format my Rust code
  - [ ] I ran **`taplo format`** to format any modified TOML files
  - [ ] I ran **`nix fmt`** to format any modified Nix code
  - [ ] I have added or updated documentation where needed
  - [ ] My changes are consistent with the rest of the codebase
- Correctness
  - [ ] I ran **`cargo test --workspace --all-features`** and all tests pass
  - [ ] I ran **`cargo clippy`** and fixed any new linter warnings
- If new changes are particularly complex:
  - [ ] My code includes comments in particularly complex areas to explain the
        logic
  - [ ] I have documented the motive for those changes in the PR body or commit
        description
- Tested on platform(s):
  - [ ] `x86_64-linux`
  - [ ] `aarch64-linux`

---

Add a :+1: [reaction] to [pull requests you find important].

[reaction]: https://github.blog/2016-03-10-add-reactions-to-pull-requests-issues-and-comments/
[pull requests you find important]: https://github.com/NotAShelf/watt/pulls?q=is%3Aopen+sort%3Areactions-%2B1-desc
