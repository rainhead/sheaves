# Kimai with Sheaves' plugin and settings built in. Upgrade by changing both the
# tag and the digest, then follow "Upgrading" in this folder's README.
FROM kimai/kimai2:2.75.0@sha256:ec645b23416da034c9b1d8e834b47ff06300583ff61019486a6c282cf031eac1

# Debian's security fixes published since Kimai built its image. Docker keeps
# this layer, so a later fix needs `kimai build --no-cache`, then `kimai up`.
RUN apt-get update \
 && apt-get upgrade -y --no-install-recommends \
 && rm -rf /var/lib/apt/lists/*

COPY plugins/SheavesBundle /opt/kimai/var/plugins/SheavesBundle
COPY local.yaml /opt/kimai/config/packages/local.yaml
