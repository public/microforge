# The CI image for web projects (mf-xxc; repo ma, a Lit design system): Node and Chromium, no Rust.
# Jobs run offline: their npm packages come from the fetch box (npm ci into a cache it hands the
# job), so nothing here is a project's dependency. Tests drive this Chromium headless, with
# --no-sandbox (gVisor is the sandbox), from CHROME_PATH; Playwright and puppeteer download no
# browser of their own. iproute2: wicket-entry sets the box's addresses up with ip -batch.
ARG BASE=wicket/claude-code:poc
FROM ${BASE} AS agent
FROM node:26.13.1-bookworm-slim@sha256:5df79989ed685e09f0a98019db4cebfb22fb9df1a53c0161664a011f7ff6b0f1
RUN apt-get update \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      ca-certificates git curl jq python3 procps iproute2 chromium fonts-liberation \
 && rm -rf /var/lib/apt/lists/* \
 && git config --system core.hooksPath /dev/null && git config --system advice.detachedHead false \
 && chromium --version
COPY --from=agent /usr/local/bin/wicket-entry /usr/local/bin/wicket-fwd /usr/local/bin/
ENV CHROME_PATH=/usr/bin/chromium PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH=/usr/bin/chromium \
    PUPPETEER_EXECUTABLE_PATH=/usr/bin/chromium PUPPETEER_SKIP_DOWNLOAD=1 PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1 \
    npm_config_offline=true npm_config_update_notifier=false
WORKDIR /workspace
ENTRYPOINT []
