import { ArrowUpRight } from 'lucide-react';
import { REPO } from '@/lib/site';

const RELEASE = 'v0.11.0';

export function ReleaseUpdates() {
  return (
    <section
      className="container release-updates"
      aria-labelledby="release-heading"
    >
      <div>
        <span className="eyebrow">RELEASE UPDATE</span>
        <h2 id="release-heading">New in {RELEASE}</h2>
        <p>
          Run responses in the background, connect Messages to MCP tools, and
          use direct vLLM inference from source.
        </p>
        <a className="text-link" href={`${REPO}/releases/tag/${RELEASE}`}>
          Read the release notes <ArrowUpRight size={16} />
        </a>
      </div>
      <div>
        <ul className="release-highlights">
          <li>
            <strong>Background Responses.</strong> Submit long-running work,
            poll its status, and cancel queued or running requests.
          </li>
          <li>
            <strong>Messages MCP connectors.</strong> Discover and call MCP
            tools, then continue the conversation in a Messages thread.
          </li>
          <li>
            <strong>Direct vLLM inference.</strong> Source builds can connect to
            a managed headless EngineCore. Packaged CLI workflows use the HTTP
            backend.
          </li>
        </ul>
        <p className="release-upgrade">
          <strong>Upgrading from 0.10?</strong> Back up stored history first.
          Databases containing older model-facing file-search history require
          fresh storage.{' '}
          <a href={`${REPO}/blob/${RELEASE}/CHANGELOG.md#upgrade-notes`}>
            Read the upgrade notes
          </a>
          .
        </p>
      </div>
    </section>
  );
}
