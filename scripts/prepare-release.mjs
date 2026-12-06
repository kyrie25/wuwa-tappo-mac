import { execFileSync } from 'node:child_process';
import { appendFileSync, mkdirSync, writeFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const versionPattern = '(0|[1-9][0-9]*)\\.(0|[1-9][0-9]*)\\.(0|[1-9][0-9]*)';
const u64Pattern = '(0|[1-9][0-9]*)';
const prereleaseLabelPattern = '[a-z](?:[a-z0-9-]*[a-z0-9])?';
const stableTagPattern = new RegExp(`^v${versionPattern}-mac\\.${u64Pattern}$`);
const prereleaseTagPattern = new RegExp(`^v${versionPattern}-mac\\.${u64Pattern}-(${prereleaseLabelPattern})\\.${u64Pattern}$`);
const tagPattern = new RegExp(`^v${versionPattern}-mac\\.${u64Pattern}(?:-(${prereleaseLabelPattern})\\.${u64Pattern})?$`);
const MAX_U64 = 18446744073709551615n;

export function isPrereleaseTag(tag) {
  return prereleaseTagPattern.test(tag);
}

function parseReleaseTag(tag) {
  const match = tagPattern.exec(tag);
  if (!match) return null;
  const revision = BigInt(match[4]);
  const prereleaseLabel = match[5] ?? null;
  const prereleaseNumber = match[6] !== undefined ? BigInt(match[6]) : null;
  if (revision > MAX_U64 || (prereleaseNumber !== null && prereleaseNumber > MAX_U64)) return null;
  return { base: `${match[1]}.${match[2]}.${match[3]}`, revision, prereleaseLabel, prereleaseNumber };
}

export function releaseTag(base, tags, requested = '', { prerelease = false } = {}) {
  if (!new RegExp(`^${versionPattern}$`).test(base)) throw new Error('Invalid application version.');
  const prefix = `v${base}-mac.`;
  const nextStableRevision = () => tags
    .filter(tag => stableTagPattern.test(tag) && tag.startsWith(prefix))
    .reduce((max, tag) => {
      const rev = BigInt(tag.slice(prefix.length));
      return rev > max ? rev : max;
    }, 0n) + 1n;
  let tag = requested;
  if (!tag) {
    const rev = nextStableRevision();
    if (prerelease) {
      const betaPrefix = `${prefix}${rev}-beta.`;
      const nextBeta = tags
        .filter(item => prereleaseTagPattern.test(item) && item.startsWith(betaPrefix))
        .reduce((max, item) => {
          const num = BigInt(item.slice(betaPrefix.length));
          return num > max ? num : max;
        }, 0n) + 1n;
      tag = `${betaPrefix}${nextBeta}`;
    } else {
      tag = `${prefix}${rev}`;
    }
  }
  const parsed = parseReleaseTag(tag);
  if (!parsed || parsed.base !== base) {
    throw new Error(`Release tag must match ${prefix}REVISION (or ${prefix}REVISION-beta.N) and use unsigned 64-bit numbers.`);
  }
  if (prerelease && parsed.prereleaseLabel === null) {
    throw new Error(`Prerelease builds must use a prerelease tag such as ${prefix}${parsed.revision}-beta.1.`);
  }
  return tag;
}

export function releaseNotes({ changelog = '', prepared = '', minimum, prerelease = false }) {
  if (!/^\d+\.\d+(?:\.\d+)?$/.test(minimum)) throw new Error('Invalid minimum macOS version.');
  if (prepared) {
    const headings = prepared.match(/^#+ .+$/gm) || [];
    if (!prepared.includes(`<!-- wuwa-mac-minimum: ${minimum} -->`) || headings.join('\n') !== '## Changelog\n## Instructions') {
      throw new Error('Prepared release notes need minimum-macOS metadata, Changelog and Instructions.');
    }
    return prepared;
  }
  if (!changelog.trim()) throw new Error('Enter a changelog in Run workflow, or commit the versioned release-notes file first.');
  if (/^\s*#/m.test(changelog)) throw new Error('Enter changelog bullet points without section headings.');
  const bullets = changelog.trim().split(/\r?\n/).filter(line => line.trim()).map(line => `- ${line.trim().replace(/^[-*]\s+/, '')}`).join('\n');
  const instructions = prerelease
    ? '- Download the DMG or ZIP matching your account region: Global or CN.\n- Install manually to test this prerelease; stable builds do not auto-update to prereleases.\n- If macOS blocks launch on a fresh install, use **System Settings → Privacy & Security → Open Anyway**.\n'
    : '- Download the DMG or ZIP matching your account region: Global or CN.\n- To update an installed app, choose Settings → Check for Updates → Update and Restart.\n';
  return `<!-- wuwa-mac-minimum: ${minimum} -->\n\n## Changelog\n\n${bullets}\n\n## Instructions\n\n${instructions}`;
}

export function prepareRelease({ projectRoot = process.cwd(), environment = process.env, execute = execFileSync } = {}) {
  const git = args => execute('git', args, { cwd: projectRoot, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] }).trim();
  const tags = git(['tag', '--list']).split('\n');
  const requested = environment.RELEASE_TAG || '';
  const requestedPrerelease = String(environment.RELEASE_PRERELEASE || '').toLowerCase() === 'true';
  if (requested && !parseReleaseTag(requested)) throw new Error('Invalid requested release tag.');
  const source = requested && tags.includes(requested) ? requested : environment.GITHUB_SHA;
  const sha = git(['rev-parse', '--verify', '--end-of-options', `${source}^{commit}`]);
  const json = filename => JSON.parse(git(['show', `${sha}:${filename}`]));
  const config = json('src-tauri/tauri.conf.json');
  const global = json('src-tauri/tauri.global.conf.json');
  const base = config.version;
  const cargo = git(['show', `${sha}:src-tauri/Cargo.toml`]).match(/^version = "([^"]+)"$/m)?.[1];
  if ([global.version || base, cargo, json('upstream-cn.json').version, json('upstream-global.json').version].some(version => version !== base)) {
    throw new Error('Both regional resources, Tauri and Cargo must use the same reviewed official version before releasing.');
  }
  const minimum = config.bundle.macOS.minimumSystemVersion;
  if ((global.bundle?.macOS?.minimumSystemVersion || minimum) !== minimum) throw new Error('Regional minimum macOS versions differ.');
  const tag = releaseTag(base, tags, requested, { prerelease: requestedPrerelease });
  const prerelease = requestedPrerelease || isPrereleaseTag(tag);
  const notesFile = `.github/release-notes/${tag}.md`;
  let prepared = '';
  try { prepared = git(['show', `${sha}:${notesFile}`]); } catch { /* New tags may use the manual changelog input. */ }
  const notes = releaseNotes({ changelog: environment.RELEASE_CHANGELOG, prepared, minimum, prerelease });
  mkdirSync(path.join(projectRoot, '.work/release'), { recursive: true });
  writeFileSync(path.join(projectRoot, '.work/release/notes.md'), notes);
  if (!tags.includes(tag)) {
    git(['tag', tag, sha]);
    git(['push', 'origin', `refs/tags/${tag}`]);
  }
  appendFileSync(environment.GITHUB_OUTPUT, `tag=${tag}\nsha=${sha}\nprerelease=${prerelease}\n`);
  appendFileSync(environment.GITHUB_STEP_SUMMARY, `## Release ${tag}${prerelease ? ' (prerelease)' : ''}\n\nSource: \`${sha}\`\n\n${notes}\n`);
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  try { prepareRelease(); }
  catch (error) { console.error(error.message); process.exitCode = 1; }
}
