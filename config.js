import openai from "./plugins/openai/plugin.js";
import files from "./plugins/files/plugin.js";
import search from "./plugins/search/plugin.js";
import patch from "./plugins/patch/plugin.js";
import process from "./plugins/process/plugin.js";
import skills from "./plugins/skills/plugin.js";

export default {
  model: "gpt-5.6-luna",
  reasoning: "low",
  serviceTier: "default",
  agentProfiles: [
    {
      name: "fast",
      description: "Simple, bounded, primarily mechanical work.",
      model: "gpt-5.6-luna",
      reasoning: "low",
      serviceTier: "default",
    },
    {
      name: "balanced",
      description: "Ordinary investigation and implementation.",
      model: "gpt-5.6-terra",
      reasoning: "medium",
      serviceTier: "default",
    },
    {
      name: "deep",
      description: "Difficult, ambiguous, high-consequence, or adversarial reasoning.",
      model: "gpt-5.6-sol",
      reasoning: "high",
      serviceTier: "default",
    },
  ],
  plugins: [
    openai(),
    files(),
    search(),
    patch(),
    process(),
    skills(),
  ],
};
