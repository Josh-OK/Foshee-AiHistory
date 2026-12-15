// The desktop dialog renders plain text. Keep the first three changes short
// and use the tagged changelog even when a release is retried from a branch.
function highlights(markdown, version) {
  const section = markdown.replace(/\r/g, "").split(/^## /m).slice(1)
    .find(part => part.split("\n", 1)[0].split(/\s/)[0] === `[${version}]`);
  if (!section) return [];

  const changes = [];
  const featured = [];
  const breaking = [];
  let group = "";
  for (const line of section.split("\n")) {
    if (line.startsWith("### ")) group = line.slice(4).trim().toLowerCase();
    const bullet = line.match(/^[-*] +(.+)/);
    if (!bullet || group === "internal") continue;

    // Use a complete bold headline when the rest of a bullet is detail.
    const headline = bullet[1].match(/^\*\*(.+?[.!?])\*\*(?:\s|$)/);
    const text = (headline?.[1] ?? bullet[1])
      .replace(/\[([^\]]+)\]\([^)]+\)/g, "$1")
      .replace(/\*\*|`/g, "").trim();
    if (!text || /^(none|no breaking changes)\.?$/i.test(text)) continue;
    const chars = Array.from(text);
    const prefix = chars.slice(0, 119).join("");
    const short = chars.length <= 120 ? text :
      prefix.match(/^.+?[.!?](?=\s)/)?.[0] ?? prefix.replace(/\s+\S*$/, "") + "…";
    if (group.startsWith("breaking")) breaking.push(`Breaking change — ${short}`);
    else if (group === "highlights") featured.push(short);
    else changes.push(short);
  }
  return [...new Set([...breaking, ...(featured.length ? featured : changes)])].slice(0, 3);
}

async function updaterNotes({ github, context, core }, release) {
  try {
    const { data } = await github.rest.repos.getContent({
      ...context.repo, path: "CHANGELOG.md", ref: `refs/tags/${release.tag_name}`,
    });
    const text = Buffer.from(data.content, "base64").toString("utf8");
    const lines = highlights(text, release.tag_name.replace(/^v/, ""));
    if (lines.length) {
      core.setOutput("highlights", lines.map(line => `- ${line}`).join("\n"));
      return lines.map(line => `• ${line}`).join("\n");
    }
  } catch (error) {
    core.warning(`Could not read release highlights: ${error.message}`);
  }
  // Older tags can lack a matching changelog. Keep the existing URL fallback.
  return `https://github.com/${context.repo.owner}/${context.repo.repo}/releases/tag/${release.tag_name}`;
}

async function publishRelease({ github, context, core }, releaseId, summary) {
  const repos = github.rest.repos;
  const target = { ...context.repo, release_id: releaseId };
  const { data: release } = await repos.getRelease(target);
  if (!release.draft && release.body?.trim()) {
    core.info("Keeping the existing published release notes.");
    return;
  }
  const { data: generated } = await repos.generateReleaseNotes({
    ...context.repo, tag_name: release.tag_name,
  });
  const body = summary ? `## Highlights\n\n${summary}\n\n${generated.body}` : generated.body;
  await repos.updateRelease({ ...target, body, draft: false });
  core.info(`Published ${release.tag_name}`);
}

module.exports = { highlights, updaterNotes, publishRelease };
