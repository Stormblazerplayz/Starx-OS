# Starx Full: login shells use the web proxy that starx-link.service serves on 127.0.0.1:3128. The host carries the traffic over the
# Orbit link, because this machine has no network card. The desktop gets the same settings from starx.service.
export http_proxy=http://127.0.0.1:3128
export https_proxy=http://127.0.0.1:3128
export HTTP_PROXY=$http_proxy
export HTTPS_PROXY=$https_proxy
export no_proxy=localhost,127.0.0.1,::1
export NO_PROXY=$no_proxy
