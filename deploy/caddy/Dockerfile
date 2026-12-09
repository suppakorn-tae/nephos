# Caddy with the Cloudflare DNS-01 provider (github.com/caddy-dns/cloudflare):
# xcaddy from the official builder image compiles it in, the runtime stage stays caddy:2.
FROM caddy:2-builder AS build
RUN xcaddy build --with github.com/caddy-dns/cloudflare
FROM caddy:2
COPY --from=build /usr/bin/caddy /usr/bin/caddy
