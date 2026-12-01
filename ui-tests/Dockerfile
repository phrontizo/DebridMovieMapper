# The browser suite of DMM's web UI: Playwright with its browsers, the two npm packages the specs
# use, and the specs. The Rust test `ui::browser` builds this image and runs it against the pages it
# serves from fixtures (docs/development.md). The tag is pinned to one Playwright release, and
# package.json pins @playwright/test to the same one.
FROM mcr.microsoft.com/playwright:v1.65.1-noble

WORKDIR /suite

COPY package.json package-lock.json ./
RUN npm ci --ignore-scripts --no-audit --no-fund && npm cache clean --force

COPY playwright.config.js ./
COPY lib ./lib
COPY specs ./specs

CMD ["./node_modules/.bin/playwright", "test"]
