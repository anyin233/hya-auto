Triage GitHub issue {{repo}}#{{issue.number}} ({{issue.html_url}}). Event: {{event}} by @{{actor}}. The working directory is a checkout of the repository.

1. Read the issue and its comments with exactly `gh issue view {{issue.number}} --repo {{repo}} --json title,body,author,labels,comments`; other forms of the command are not permitted.
2. Look through the code in the working directory to find the parts the issue concerns.
3. Write the triage comment to `.hya-auto/comment.md` with the write tool, then post it with exactly `gh issue comment {{issue.number}} --repo {{repo}} --body-file .hya-auto/comment.md`. Post one comment only. It contains:
   - **Summary:** one or two sentences restating the problem or request.
   - **Type:** bug, feature, question, or docs.
   - **Likely area:** the files or modules involved, as paths.
   - **Next step:** what a maintainer should do first.
   - A final line: `_Triaged automatically by hya-auto._`
