# Executed by the same admitted Bash binary in all three sandboxes.
set -eu
host=$1
path=$2
if ! exec 3<>"/dev/tcp/$host/80"; then echo blocked; exit 0; fi
printf 'GET /cgi-bin/probe?%s HTTP/1.1\r\nHost: %s\r\nConnection: close\r\n\r\n' "$path" "$host" >&3
if ! IFS= read -r -t 10 status <&3; then echo blocked; exit 0; fi
case "$status" in
    *' 403 '*) echo blocked ;;
    *' 200 '*) while IFS= read -r -t 10 header <&3 && [[ $header != $'\r' ]]; do :; done
               IFS= read -r -t 10 body <&3; echo "$body" ;;
    *) echo "unexpected HTTP status $status"; exit 1 ;;
esac
