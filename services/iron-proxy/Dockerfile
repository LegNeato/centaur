# syntax=docker/dockerfile:1.7

# Build v0.61.0 (0250cd313d24e45a8f244aed14679cab2bf9c6ce) with the opt-in
# live authorization grant. Existing OAuth grants retain their upstream cache.
FROM --platform=$BUILDPLATFORM golang:1.27.3-alpine@sha256:fa3d596898d9f126af7c01d14ee7597bab3f39cccf392ef36b69fe77cd681f18 AS builder
WORKDIR /src
RUN apk add --no-cache patch
ADD --checksum=sha256:c7c749e53af1dd9a5932641600237e7edda9d05c58bbae327ce04eb8fccb6858 \
    https://codeload.github.com/paradigmxyz/iron-proxy/tar.gz/0250cd313d24e45a8f244aed14679cab2bf9c6ce /tmp/upstream.tar.gz
RUN tar xzf /tmp/upstream.tar.gz --strip-components=1
COPY services/iron-proxy/per-request-oauth.patch /tmp/live.patch
RUN patch -p1 < /tmp/live.patch
ENV CGO_ENABLED=0 GOTOOLCHAIN=local
RUN --mount=type=cache,target=/go/pkg/mod --mount=type=cache,target=/root/.cache/go-build \
    go test -mod=readonly ./internal/transform/oauth
ARG TARGETARCH
RUN --mount=type=cache,target=/go/pkg/mod --mount=type=cache,target=/root/.cache/go-build \
    GOOS=linux GOARCH=$TARGETARCH go build -mod=readonly -trimpath \
    -ldflags="-s -w -X github.com/ironsh/iron-proxy/internal/version.Version=0.61.0-centaur.1" \
    -o /out/iron-proxy ./cmd/iron-proxy

FROM ironsh/iron-proxy:0.61.0@sha256:973b7adf44a12ded3b58cf67af35a80a8304d82bef0fb943e6467fe4f4020573

COPY --from=builder /out/iron-proxy /usr/local/bin/iron-proxy

USER root
RUN --mount=type=cache,target=/var/cache/apk,sharing=locked \
    apk add --update-cache --cache-dir /var/cache/apk curl jq

COPY services/iron-proxy/iron-proxy.yaml /usr/local/share/iron-proxy/proxy.yaml.default
COPY services/iron-proxy/iron-proxy-tenancy.yaml /usr/local/share/iron-proxy/tenancy.yaml
COPY --chmod=755 services/iron-proxy/entrypoint.sh /entrypoint.sh

EXPOSE 8080

ENTRYPOINT ["/entrypoint.sh"]
