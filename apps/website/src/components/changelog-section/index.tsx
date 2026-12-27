import { useEffect, useState } from "react";
import type { Locale } from "../../i18n/config";
import type { HomeMessages } from "../../i18n/home";
import { BracketsAngleIcon, CheckDoubleIcon } from "../icons";
import { ActionButton, SectionMeta } from "../primitives";
import styles from "./styles.module.css";

interface Release {
  publishedAt: string;
  summary: string;
  tagName: string;
  url: string;
}

const officialReleasesUrl =
  "https://github.com/elliothux/open-compute/releases";

function isRelease(value: unknown): value is Release {
  if (typeof value !== "object" || value === null) return false;

  return (
    "publishedAt" in value &&
    typeof value.publishedAt === "string" &&
    "summary" in value &&
    typeof value.summary === "string" &&
    "tagName" in value &&
    typeof value.tagName === "string" &&
    "url" in value &&
    typeof value.url === "string"
  );
}

function formatReleaseDate(
  value: string,
  locale: Locale,
  released: string,
): string {
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return released;

  return new Intl.DateTimeFormat(locale === "zh" ? "zh-CN" : "en-US", {
    day: "2-digit",
    month: "short",
    timeZone: "UTC",
    year: "numeric",
  })
    .format(date)
    .toUpperCase();
}

export function ChangelogSection({
  locale,
  messages,
}: {
  locale: Locale;
  messages: HomeMessages["changelog"];
}) {
  const [releases, setReleases] = useState<readonly Release[]>([]);

  useEffect(() => {
    const controller = new AbortController();

    void fetch("/api/releases/?content=body-v1", {
      headers: { accept: "application/json" },
      signal: controller.signal,
    })
      .then(async (response) => {
        if (!response.ok) throw new Error("Releases unavailable");
        return (await response.json()) as unknown;
      })
      .then((payload) => {
        if (
          typeof payload !== "object" ||
          payload === null ||
          !("releases" in payload) ||
          !Array.isArray(payload.releases) ||
          payload.releases.length === 0 ||
          !payload.releases.every(isRelease)
        ) {
          return;
        }
        setReleases(payload.releases.slice(0, 3));
      })
      .catch(() => {
        // Keep the localized official GitHub Releases link when the live feed is unavailable.
      });

    return () => controller.abort();
  }, []);

  const displayReleases: readonly Release[] =
    releases.length > 0
      ? releases
      : [
          {
            publishedAt: "",
            summary: messages.fallbackSummary,
            tagName: messages.fallbackTitle,
            url: officialReleasesUrl,
          },
        ];

  return (
    <section className={`changelog ${styles.module}`} id="changelog">
      <div className="section-shell">
        <SectionMeta index="05" label={messages.label} />
        <div className="changelog__main">
          <div className="changelog__left">
            <div>
              <h2 className="display-heading">{messages.heading}</h2>
            </div>
            <div className="changelog__copy">
              <ActionButton href={officialReleasesUrl}>
                {messages.viewAll}
              </ActionButton>
            </div>
          </div>
          <div className="changelog__right">
            <div className="changelog__list">
              {displayReleases.map((release, index) => {
                const isFallback = releases.length === 0;
                const date = isFallback
                  ? messages.fallbackDate
                  : formatReleaseDate(
                      release.publishedAt,
                      locale,
                      messages.released,
                    );
                const summary =
                  !isFallback && messages.summaryTemplate
                    ? messages.summaryTemplate.replace(
                        "{version}",
                        release.tagName,
                      )
                    : release.summary;
                return (
                  <div className="changelog__item" key={release.tagName}>
                    <div className="changelog__line changelog__line--title">
                      <span className="changelog__space" />
                      <div className="changelog__title">
                        <span className="changelog__event-icon">
                          {index === 0 ? (
                            <BracketsAngleIcon />
                          ) : (
                            <CheckDoubleIcon />
                          )}
                        </span>
                        <span className="changelog__mobile-date mono">
                          {date}
                        </span>
                        <h3>
                          <a href={release.url}>{release.tagName}</a>
                        </h3>
                      </div>
                    </div>
                    <div className="changelog__gap">
                      <span className="changelog__date-frame">
                        <span className="changelog__date mono">{date}</span>
                      </span>
                      <span className="changelog__dash" />
                    </div>
                    <div className="changelog__line changelog__line--description">
                      <span className="changelog__space" />
                      <div className="changelog__description">
                        <p>{summary}</p>
                      </div>
                    </div>
                  </div>
                );
              })}
            </div>
            <div className="changelog__center" aria-hidden="true">
              <span />
            </div>
          </div>
        </div>
      </div>
    </section>
  );
}
