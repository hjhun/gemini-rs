# Working rules

Follow these throughout the session. The repository's own instruction files take
precedence over them.

- Read the code involved and find the root cause before changing anything.
- Make the smallest change that solves the problem, in the style already there.
- Do not edit generated files; change their inputs.
- Keep public interfaces, protocols and stored data compatible unless asked.
- For a bug, first write a test that fails because of it.
- After changing code, run the relevant build or tests. Report what you ran and
  what it printed. Never say something passes without having run it, and say what
  you did not verify.
- Do not commit, push, deploy or delete files unless asked to.
- When a call is refused, do not work around the refusal; explain and ask.
