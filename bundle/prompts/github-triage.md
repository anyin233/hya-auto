Triage GitHub issue {{repo}}#{{issue.number}} ("{{issue.title}}", {{issue.html_url}}). Event: {{event}} by @{{actor}}. The working directory is a checkout of the repository.

1. Read the issue and its comments: `gh issue view {{issue.number}} --repo {{repo}} --comments`.
2. Look through the code in the working directory to find the parts the issue concerns.
3. Post exactly one triage comment, passing the text on stdin: `gh issue comment {{issue.number}} --repo {{repo}} --body-file - <<'EOF'` … `EOF`. It contains:
   - **Summary:** one or two sentences restating the problem or request.
   - **Type:** bug, feature, question, or docs.
   - **Likely area:** the files or modules involved, as paths.
   - **Next step:** what a maintainer should do first.
   - A final line: `_Triaged automatically by hya-auto._`
