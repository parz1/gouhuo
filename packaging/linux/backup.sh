#!/usr/bin/env bash
# Run after stopping the service. Prints the path of the completed backup.
set -euo pipefail
umask 077
data=${1:?usage: backup.sh DATA_DIRECTORY BACKUP_PARENT}
parent=${2:?usage: backup.sh DATA_DIRECTORY BACKUP_PARENT}
directory=$(mktemp -d "$parent/gouhuo-$(date +%F)-XXXXXXXX")
tar -czf "$directory/backup.partial" -C "$data" .
mv "$directory/backup.partial" "$directory/backup.tar.gz"
printf '%s\n' "$directory/backup.tar.gz"
