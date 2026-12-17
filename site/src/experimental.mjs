// What the site labels Experimental: features that work and are tested but
// haven't had much daily use yet. Each label on the site comes from here:
// the sidebar's badges (astro.config.mjs) and <Experimental of="…" /> on
// pages and the landing page. Set a feature to false and every label of it
// comes off; a name not listed here fails the build.

/** @type {Record<"calls" | "fleet" | "composer" | "herdr", boolean>} */
export const experimental = {
  // Calls: a call's transcript, and what the Listener proposes from it.
  calls: true,
  // The fleet: workers and runs on other Macs, paired hubs, answering
  // across Macs, and the pen.
  fleet: true,
  // The composer's commands: @agent and @all, /ask, /decide and /task.
  // Plain messages and notes in the composer aren't experimental.
  composer: true,
  // Herdr as a runtime. Rex is the one the site recommends and shows first.
  herdr: true,
};

export const label = "Experimental";

/** Is this feature labelled? Throws on a name the list doesn't have. */
export function isExperimental(/** @type {string} */ of) {
  if (!Object.hasOwn(experimental, of)) {
    throw new Error(`experimental.mjs has no feature "${of}": one of ${Object.keys(experimental).join(", ")}`);
  }
  return experimental[/** @type {keyof typeof experimental} */ (of)];
}

/** A sidebar badge for the feature, or nothing once it's no longer labelled. */
export const badge = (/** @type {string} */ of) =>
  isExperimental(of) ? { badge: { text: label, variant: /** @type {const} */ ("caution") } } : {};
