# The browser suite of DMM's web UI: Playwright with its browsers, the two npm packages the specs
# use, and the specs. The Rust test `ui::browser` builds this image and runs it against the pages it
# serves from fixtures (docs/development.md). The base is pinned to one Playwright release by its
# tag and by its digest, and package.json pins @playwright/test to the same release.
FROM mcr.microsoft.com/playwright:v1.65.1-noble@sha256:1507cbfc550a63a6b7396791ca4f00df17beb56342d2447b3f106c306f525579

WORKDIR /suite

# The generic sans-serif face, which the browsers draw `system-ui` with: Liberation Sans, which has
# a bold face, in place of WenQuanYi Zen Hei, which has none (fonts.conf says why).
COPY fonts.conf /etc/fonts/local.conf

COPY package.json package-lock.json ./
RUN npm ci --ignore-scripts --no-audit --no-fund && npm cache clean --force

COPY playwright.config.js ./
COPY lib ./lib
COPY specs ./specs

CMD ["./node_modules/.bin/playwright", "test"]
