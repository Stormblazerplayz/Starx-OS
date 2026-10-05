# Starx Lite: the only way out of this machine is starx-agent's web proxy on
# 127.0.0.1:3128 (carried over the Orbit link). Point login shells at it, the
# same as the desktop session.
export http_proxy=http://127.0.0.1:3128
export https_proxy=http://127.0.0.1:3128
export HTTP_PROXY=$http_proxy
export HTTPS_PROXY=$https_proxy
export no_proxy=localhost,127.0.0.1,::1
export NO_PROXY=$no_proxy
