const test = require("node:test");
const assert = require("node:assert/strict");
const { highlights, updaterNotes, publishRelease } = require("./release-notes.cjs");

const changelog = `## [Unreleased]
- Future work
## [2.2.60] - 2026-12-31
- Another release
## [2.2.6] - 2026-12-15
### Changed
- **Open large logs faster.** Details about loading.
- Read [Trae](https://example.org) history stored in \`SQLite\`.
### Internal
- Adjust CI
### Fixed
- Keep your place
- Fourth change
### Breaking
- None.
## [2.2.5]
- Earlier release`;

test("isolates the exact release and produces three plain-text lines", () => {
  assert.deepEqual(highlights(changelog.replaceAll("\n", "\r\n"), "2.2.6"), [
    "Open large logs faster.", "Read Trae history stored in SQLite.", "Keep your place",
  ]);
  assert.deepEqual(highlights(changelog, "2.2.0"), []);
});

test("prioritizes explicit highlights and real breaking changes", () => {
  const text = `## [1.0.0]
### Added
- Other changes
### Highlights
- Find conversations faster
### Breaking
- Update the API path`;
  assert.deepEqual(highlights(text, "1.0.0"), [
    "Breaking change — Update the API path", "Find conversations faster",
  ]);
  assert.deepEqual(highlights(text.replace("Update the API path", "No breaking changes."), "1.0.0"),
    ["Find conversations faster"]);
});

test("shortens long entries without splitting Unicode code points", () => {
  const text = `## [1.0.0]\n- Start here. ${"More detail ".repeat(20)}\n- ${"🌊".repeat(150)}`;
  assert.deepEqual(highlights(text, "1.0.0"), ["Start here.", "🌊".repeat(119) + "…"]);
});

function fixture() {
  const output = {};
  const core = { setOutput: (key, value) => { output[key] = value; }, info() {}, warning() {} };
  const context = { repo: { owner: "owner", repo: "viewer" } };
  const release = { tag_name: "v2.2.6", draft: true };
  const repos = {
    getRelease: async () => ({ data: release }),
    generateReleaseNotes: async () => ({ data: { body: "## What's Changed\n- PR list" } }),
    updateRelease: async request => { output.published = request; },
  };
  return { core, context, github: { rest: { repos } }, repos, release, output };
}

test("reads the tag even on a manual retry and keeps the generated PR list", async () => {
  const api = fixture();
  api.repos.getContent = async params => {
    api.output.request = params;
    return { data: { content: Buffer.from(changelog).toString("base64") } };
  };
  const notes = await updaterNotes(api, api.release);
  assert.deepEqual(api.output.request, {
    ...api.context.repo, path: "CHANGELOG.md", ref: "refs/tags/v2.2.6",
  });
  assert.equal(notes, "• Open large logs faster.\n• Read Trae history stored in SQLite.\n• Keep your place");
  await publishRelease(api, 42, api.output.highlights);
  assert.deepEqual(api.output.published, {
    ...api.context.repo, release_id: 42, draft: false,
    body: "## Highlights\n\n" + notes.replaceAll("• ", "- ") + "\n\n## What's Changed\n- PR list",
  });
});

test("unavailable changelog keeps the tag URL and generated notes", async () => {
  const api = fixture();
  api.repos.getContent = async () => { throw new Error("Not found"); };
  assert.equal(await updaterNotes(api, api.release), "https://github.com/owner/viewer/releases/tag/v2.2.6");
  await publishRelease(api, 42, api.output.highlights);
  assert.equal(api.output.published.body, "## What's Changed\n- PR list");
});

test("a retry preserves edited public notes", async () => {
  const api = fixture();
  Object.assign(api.release, { draft: false, body: "Measured results" });
  await publishRelease(api, 42, "- New summary");
  assert.equal(api.output.published, undefined);
});
