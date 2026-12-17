// @ts-check
import { fileURLToPath } from "node:url";
import { defineConfig } from "astro/config";
import starlight from "@astrojs/starlight";
import csp from "./src/integrations/csp.mjs";
import prune from "./src/integrations/prune.mjs";
import { badge } from "./src/experimental.mjs";

// The repo's root: screenshots come from ../docs/images, one source for the
// README and the site.
const repo = fileURLToPath(new URL("..", import.meta.url));

export default defineConfig({
  site: "https://getwheelhouse.dev",
  trailingSlash: "ignore",
  // Starlight highlights code with Expressive Code, not Astro's Shiki.
  markdown: { syntaxHighlight: false },
  vite: {
    server: { fs: { allow: [repo] } },
    // Where the captures are on disk, for shots.ts to read a phone
    // capture's edges at build time (the glob only gives built URLs).
    define: { __WH_IMAGES__: JSON.stringify(fileURLToPath(new URL("../docs/images/", import.meta.url))) },
  },
  integrations: [
    starlight({
      title: "Wheelhouse",
      disable404Route: true,
      description:
        "Every piece of agent work as a docket, on a record you can check. Talk to your agents, review PRs, build issues, and check what happened, from your Mac or your phone.",
      favicon: "/favicon.svg",
      // In the phone's menu; the header draws its own link on wider screens.
      social: [{ icon: "github", label: "GitHub", href: "https://github.com/captjt/wheelhouse" }],
      customCss: ["@fontsource-variable/inter/opsz.css", "./src/styles/tokens.css", "./src/styles/theme.css"],
      components: {
        Header: "./src/components/Header.astro",
        SiteTitle: "./src/components/SiteTitle.astro",
        PageTitle: "./src/components/PageTitle.astro",
        Footer: "./src/components/Footer.astro",
      },
      expressiveCode: {
        themes: ["github-dark-default", "github-light-default"],
        styleOverrides: {
          borderRadius: "8px",
          borderColor: "var(--sl-color-hairline)",
          codeFontFamily: "var(--__sl-font-mono)",
          uiFontFamily: "var(--__sl-font)",
          frames: { shadowColor: "transparent" },
        },
      },
      head: [
        { tag: "meta", attrs: { property: "og:image", content: "https://getwheelhouse.dev/social-preview.png" } },
        { tag: "meta", attrs: { name: "twitter:card", content: "summary_large_image" } },
      ],
      sidebar: [
        {
          label: "Start here",
          items: [
            { label: "What is Wheelhouse", slug: "start/introduction" },
            { label: "Install", slug: "start/install" },
            { label: "A day with it", slug: "start/tour" },
          ],
        },
        {
          label: "Concepts",
          items: [
            { label: "Dockets", slug: "concepts/dockets" },
            { label: "The record", slug: "concepts/record" },
            { label: "Agents on a docket", slug: "concepts/agents" },
            { label: "Rex and Herdr", slug: "concepts/runtimes" },
          ],
        },
        {
          label: "Protocols",
          items: [
            { label: "Inbox and Chat", slug: "features/inbox-chat" },
            { label: "Review", slug: "features/review" },
            { label: "Build", slug: "features/build" },
            { label: "Verify", slug: "features/verify" },
            { label: "Recap", slug: "features/recap" },
            { label: "Traffic", slug: "features/traffic" },
            { label: "Calls", slug: "features/calls", ...badge("calls") },
            { label: "Images", slug: "features/images" },
            { label: "Memory", slug: "features/memory" },
          ],
        },
        {
          label: "Apps",
          items: [
            { label: "Wheelhouse.app", slug: "apps/mac" },
            { label: "Web and phone", slug: "apps/web-phone" },
            { label: "Keyboard shortcuts", slug: "apps/shortcuts" },
          ],
        },
        {
          label: "Fleet",
          // One badge on the group, none on its pages; a feature that is a single
          // page (Calls) has its own. Each page still opens with the aside.
          ...badge("fleet"),
          items: [
            { label: "Your Macs, one fleet", slug: "fleet/overview" },
            { label: "Add a Mac as a worker", slug: "fleet/workers" },
            { label: "Start runs on any Mac", slug: "fleet/runs" },
            { label: "When a Mac sleeps", slug: "fleet/asleep" },
            { label: "Review and Build in a fleet", slug: "fleet/controllers" },
            { label: "How it stays correct", slug: "fleet/correct" },
            // Paired hubs: the old way, until they're removed.
            { label: "Pair two hubs (legacy)", slug: "fleet/pair" },
            { label: "Answer from either Mac (legacy)", slug: "fleet/answer" },
            { label: "Hand off work with the pen (legacy)", slug: "fleet/pen" },
          ],
        },
        {
          label: "Teams",
          items: [
            { label: "How teams work", slug: "teams/overview" },
            { label: "Start a workspace", slug: "teams/start" },
            { label: "A workspace hub on GCP", slug: "teams/gcp" },
          ],
        },
        {
          label: "Reference",
          items: [
            { label: "The wh CLI", slug: "reference/cli" },
            { label: "Settings", slug: "reference/settings" },
            { label: "Configuration", slug: "reference/configuration" },
            { label: "Security", slug: "reference/security" },
          ],
        },
      ],
    }),
    // After Starlight: drop the captures no page shows, then a CSP per page,
    // from its own inline scripts and styles.
    prune(),
    csp(),
  ],
});
