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
  plugins: [
    openai(),
    files(),
    search(),
    patch(),
    process(),
    skills(),
  ],
};
