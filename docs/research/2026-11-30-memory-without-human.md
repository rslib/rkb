# Memory without humans (2026-11-30)

Short answer: adding lessons has some evidence. Removal has little. I found no test of narrow-to-wide promotion. [opinion]

## Scope
- Claude Code: auto memory is per repo and per machine. No promotion step is described. [documented] https://code.claude.com/docs/en/memory.md
- Codex: one store per Codex home. The v1 prompt requires an `applies_to` cwd and reuse rule on each block. [documented] https://raw.githubusercontent.com/openai/codex/main/codex-rs/memories/write/templates/memories/consolidation.md
- Copilot: picks repo fact or user preference by who it applies to. If unclear, it asks. [documented] https://docs.github.com/en/copilot/concepts/agents/copilot-memory
- ECC: project by default (git remote hash). The observer may write "universal" items as global. No project means global. [documented] https://github.com/affaan-m/ECC/blob/main/skills/continuous-learning-v2/SKILL.md
- ECC promotion needs one ID in 2+ projects at average confidence 0.8. The code asks y/N unless `--force`, and the observer is off by default. [documented] https://github.com/affaan-m/ECC/blob/main/skills/continuous-learning-v2/scripts/instinct-cli.py https://github.com/affaan-m/ECC/blob/main/skills/continuous-learning-v2/SKILL.md
- Hermes: scope is per profile. I saw no project scope. [documented] https://hermes-agent.nousresearch.com/docs/user-guide/features/memory
- Letta: the agent decides where a lesson goes. [documented] https://docs.letta.com/letta-code/memory
- Gemini CLI: a human approves each item. [documented] https://geminicli.com/docs/cli/auto-memory.md
- Cursor staff said Memories was removed (https://forum.cursor.com/t/are-my-memories-gone/144057), later that only its UI was (https://forum.cursor.com/t/memory-tool-dissapeared/148405). [documented]

Does wrong scope hurt?
- Code repair: global skills scored 0.785, task-family skills 0.848, no learning 0.793. Harmful accepted updates: 6 of 12 global, 0 of 63 scoped. Family labels were given. [measured] https://arxiv.org/abs/2609.29144
- Unrelated same-repo history tended to raise mean harm from 7.1% to 8.0%, and 2.5% to 3.7%, on two task sets. [measured] https://arxiv.org/abs/2610.27524
- Cross-domain memory gained 3.7% on average. Abstract insights transferred well; raw traces often hurt. [measured] https://arxiv.org/abs/2604.14004
- General plus repo-level knowledge cut one agent from 42% to 31% (45 tasks). [measured] https://arxiv.org/abs/2505.23422
- I found no project/machine/global comparison. [opinion]

## Downgrade and forget
In the worst of three cases, agents used a stale test path in 78 of 80 runs, none after the fix. Nearly all still passed. [measured] https://arxiv.org/abs/2611.09802

- Claude Code: no age decay described. At the 200-line or 25KB index limit, Claude is told to trim. [documented] https://code.claude.com/docs/en/memory.md
- Codex: memories unused for 30 days (default) leave consolidation input; use count ranks the rest. A citation counts as use. [documented] https://raw.githubusercontent.com/openai/codex/main/codex-rs/state/src/runtime/memories.rs https://raw.githubusercontent.com/openai/codex/main/codex-rs/config/src/types.rs
- Copilot: checks code citations, then upvotes or downvotes. Low items stop being used. Expiry is 90 days; upvotes reset it, retrieval does not. [documented] https://docs.github.com/en/copilot/concepts/agents/copilot-memory
- Cursor Bugbot: PR reactions, replies and reviewer comments promote or disable rules. The signals are human. [documented] https://cursor.com/blog/bugbot-learning
- Hermes: over-limit memory writes fail until the agent trims. [documented] https://hermes-agent.nousresearch.com/docs/user-guide/features/memory Unused skills go stale at 14 days, archived at 30. [documented] https://hermes-agent.nousresearch.com/docs/user-guide/features/curator
- ECC: a prompt file lists -0.1 per contradiction and -0.02 per idle week. [documented] https://github.com/affaan-m/ECC/blob/main/skills/continuous-learning-v2/agents/observer.md I found no code for either. The loop prompt sets confidence by frequency. [documented] https://raw.githubusercontent.com/affaan-m/ECC/main/skills/continuous-learning-v2/agents/observer-loop.sh
- ACE: bullets carry helpful/harmful counters. [documented] https://arxiv.org/abs/2510.04618 Official code applies only ADD and can merge duplicates; DELETE is a TODO. [documented] https://raw.githubusercontent.com/ace-agent/ace/main/playbook_utils.py
- ExpeL: insights start at 2, move with votes, and die at 0. I saw no ablation of this. [documented] https://arxiv.org/abs/2308.10144
- Zep/Graphiti: contradicted facts are marked invalid, not deleted. [documented] https://github.com/getzep/graphiti Knowledge-update score versus full context: up 6.5% (gpt-4o), down 3.4% (mini). Invalidation was not isolated. [measured] https://arxiv.org/abs/2501.13956
- Mem0: moved to ADD-only; says deletes sometimes lost useful data. [documented] https://mem0.ai/blog/mem0-the-token-efficient-memory-algorithm Optional decay only re-ranks. [documented] https://docs.mem0.ai/platform/features/memory-decay
- A-MEM: rewrites neighbor notes. This helped chat QA; forgetting was untested. [measured] https://arxiv.org/abs/2502.12110
- MemGPT summarizes evicted messages. [documented] https://arxiv.org/abs/2310.08560 Letta "dreaming" consolidates in background, with no approval needed. [documented] https://docs.letta.com/letta-code/memory

Signals:
- Success with low-utility deletion and ground-truth judge: 38.67 to 42.06, 51.00 to 51.81, 85.40 to 89.60, but 70.95 to 69.80. Weaker judges gave mixed results. Storing everything lost to frozen memory in all four agents. Not coding agents. [measured] https://arxiv.org/abs/2505.16067
- "Unused" is noisy: 51% to 80% of relevant delivered entries went unused. [measured] https://arxiv.org/abs/2611.01718
- Logs cannot score never-retrieved memories. On two chat benchmarks this hit 54% and 67% of needed ones. [measured] https://arxiv.org/abs/2610.02070
- I found no isolated test of user-correction or contradiction signals. [opinion]

## Evidence versus design claim
- Best no-human evidence, vendor data: Copilot agents caught seeded false memories. Review precision rose 3%, recall 4%. Merge rate was 90% versus 83%. The A/B tests all of memory, not expiry. [measured] https://github.blog/ai-and-ml/github-copilot/building-an-agentic-memory-system-for-github-copilot/
- ACE gained 14.8% on AppWorld without labels. One online finance test without labels lost: 67.3 versus 70.7. [measured] https://arxiv.org/abs/2510.04618
- Caution: 11 of 12 solver and memory pairs did not beat no memory. [measured] https://arxiv.org/abs/2609.23570
- Caution: self-written skills, made before solving, scored 8.1 to 11.5 points below no skills. [measured] https://arxiv.org/abs/2602.12670
- Design claims, no isolated coding-agent test found: promotion, confidence decay, counters, 30-day windows, size caps, Mem0 decay, Bugbot disable, Zep invalidation, Letta dreaming. [opinion]

## Top 3 for one developer, across harnesses
1. Verify before use. Store a file line or command. Failed check: downgrade. Passed check: refresh expiry. [opinion] https://github.blog/ai-and-ml/github-copilot/building-an-agentic-memory-system-for-github-copilot/
2. Gate writes on a hard signal: test result, exit code, or explicit correction. [opinion] https://arxiv.org/abs/2505.16067 In ExpeL on HotpotQA, adding self-reflections cut 39% to 29%. [measured] https://arxiv.org/abs/2308.10144
3. Scope narrow by default and inject only matches. Widen only abstract lessons after a second project confirms them. Narrow retrieval has support; this widening rule has none. [opinion] https://arxiv.org/abs/2609.29144

Skip usage counters. One developer yields little data per item. Archive, do not delete. [opinion] https://arxiv.org/abs/2610.02070

Limits: many preprints, read in part. Uncited lines are my judgment.
