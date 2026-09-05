# Why I ditched herdr

## I liked herdr's approach

Let me get it out first, `herdr` was the first app that showed enough benefits to make me
consider ditching `tmux` in favour for it. `tmux` has been my daily partner for 20+ years
and I really like Nicholas Marriot, so that was a hard decision for me. I put `herdr` to 
the test for several weeks, before I gave up on it.

## What bothered me with herdr?

There were a few things that bothered me in my day to day experience enough to finally
revert back. They may not be the same for you and you can overlook them, fine, I don't
claim authority over somebody else's tastes. And before you ask: "Hey, why didn't you write
an issue or even better a PR?", I recommend to have a look at the sheer number of issues,
PRs and Discussions on `herdr`'s github repo. That is what overwhelming success looks like.
And that is "overwhelming". I had my own solution vibe-coded in less than a day. Much less
than going through the hassle of understanding `herdr`'s codebase and then be at the mercy of
when this PR is going to be in or even IF it is going in at all.

List of my gripes:

- no sharing of the session between multiple instances, e.g. with monitors of different
  sizes. `tmux` solved that all 20 years ago.
- screen and cursor flickering. Even during normal typing the cursor flickered a lot and
  position jumped a character cell back and forth, especially if in neovim autocompletions
  or suggestions were shown.
- the tab names are set manually. No automatic display of process names, no display of
  the tab number for switching with <prefix>-#
- so then you set the name like "4 compile". Perfect, you can switch to it with <prefix>-4.
  Then you close tab number 3. And now 4 is 3. So you have to live with that or rename all
  of your 7 tabs above 3. Or you do not use numbers in titles and then you have to remember
  or count all tabs. After 6 I tell you it is guesswork.
- And then there is no switching between the last tab and this tab, going back and forth 
  between two tabs is happening a lot and they are almost never adjacent.
- no double keybindings - for each action you can have only ever ONE keybinding. No "every
  way leads to Rome".
- `herdr` enforces its own cursor style. Does not honour escape sequences. Breaks the shell
  and pi.
- Why is worktree support coded therein? That is the task of a git client not an agent 
  display / orchestration layer.
- `herdr`'s workspaces are exactly like `tmux` sessions. No need to re-invent the wheel.
- you cannot close the last session - herdr respawns a shell. You have to detach and kill
  the server manually.
- only a preference: but I don't get, why there are two lists separate from each other. 
- `clear` in a pane resets the scrollback buffer completely
- 


