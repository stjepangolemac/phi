# Models, providers, and selection

Use `phi --json status` to inspect the effective model, reasoning effort, and service tier. A provider supplies models; models advertise supported reasoning and tiers; configuration supplies defaults. Do not infer availability from old documentation: configuration validation checks selections against the active catalog. A provider must be configured and authenticated; follow its documented sign-in flow without reading, echoing, or moving credentials.

`config.js` supplies default `model`, `reasoning`, and `serviceTier`. Interface selections persist as preferences and override defaults for later new sessions while valid; invalid saved choices fall back to active defaults. A conversation selection changes that conversation. A configuration edit affects later new and resumed turns after adoption, not previous messages. Use `/model`, `/reasoning`, or `/service-tier` for interactive selection and `/reload` after config edits; verify on a later turn.

`agentProfiles` are complete model/reasoning/tier presets for a child agent only. Without a named profile, a child inherits its parent's exact selection; it cannot change the parent. For failure, inspect status and validate configuration, then distinguish authentication from an unavailable model, unsupported reasoning/tier, or stale preference. Correct one cause and verify.
