FROM node:24-alpine

# Runtime for every plane the Rust server hosts:
# - node + npm: hosted CLIs installed through npx, and the console build
# - uv/uvx: Python-based MCP servers from the Market catalog
# - docker CLI: docker-kind Market entries (e.g. markitdown) run as siblings
# APK_MIRROR / NPM_REGISTRY let slow or blocked networks use a local mirror.
ARG APK_MIRROR=dl-cdn.alpinelinux.org
ARG NPM_REGISTRY=https://registry.npmjs.org
# The Go toolchain is deliberately absent: no catalog entry uses `go`.
ARG WITH_GO=false
RUN sed -i "s#dl-cdn.alpinelinux.org/alpine#${APK_MIRROR}#g" /etc/apk/repositories && \
    apk add --no-cache curl docker-cli tar unzip $([ "$WITH_GO" = "true" ] && echo go) && \
    curl -LsSf https://astral.sh/uv/install.sh | sh && \
    mv /root/.local/bin/uv /root/.local/bin/uvx /usr/local/bin/ && \
    rm -rf /root/.local

# The Rust server, CLI and node agent are static musl binaries built in CI.
# Actions artifacts do not preserve file modes, so the executable bit is set
# here rather than trusted from the upload.
COPY bin/toolhome-server bin/toolhome bin/toolhome-node /usr/local/bin/
RUN chmod 0755 /usr/local/bin/toolhome-server /usr/local/bin/toolhome /usr/local/bin/toolhome-node

ENV NODE_ENV=production
ENV TOOLHOME_HOST=0.0.0.0
ENV TOOLHOME_PORT=3344
ENV TOOLHOME_DATA_DIR=/data
ENV TOOLHOME_WEB_DIR=/app/web-dist

WORKDIR /app
COPY web/dist ./web-dist
# Kept for hosted CLIs that resolve package metadata from the app directory.
COPY package.json ./
RUN mkdir -p /data && chown -R node:node /data /app
USER node

EXPOSE 3344
VOLUME ["/data"]
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD ["node", "-e", "fetch('http://127.0.0.1:3344/healthz').then(r=>{if(!r.ok)process.exit(1)}).catch(()=>process.exit(1))"]
CMD ["toolhome-server", "serve"]
