# Agent checks

## DESIGN.md is up to date
Compare the change with `DESIGN.md`. Pass if every behaviour, option, default or decision that the
change adds or alters is described there correctly, including "What works so far". Also pass if the
change alters none of these, for example a pure refactoring. Otherwise fail, and list each
difference with the section it belongs to.

Fail too if the change removes a "(proposed)" or "(unverified)" marker without a confirmation by
the user or a test that proves the point.
