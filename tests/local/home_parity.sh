#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Nextcloud GmbH and Nextcloud contributors
# SPDX-License-Identifier: AGPL-3.0-or-later
#
# Differential check: the sidecar's native address-book HOME listing against
# PHP's, on the disposable Nextcloud harness.
#
# PROPFIND on /remote.php/dav/addressbooks/users/alice/ (with and without a
# trailing slash), Depth 0 and Depth 1, allprop. Depth 1 is the interesting
# one: the home node, alice's owned book, the book shared from bob, and the
# two app-generated collections that PHP serves from plugins and the sidecar
# now synthesises natively:
#   z-server-generated--system
#   z-app-generated--contactsinteraction--recent
#
# setup.sh already creates alice, her owned book and the bob->alice share, so
# this script only seeds the app-generated data (the system row, the
# contactsinteraction config and a recent contact) plus the fresh-token marker
# the sidecar's app-password fast path needs.
#
# Run ./setup.sh first. It mutates only the throwaway harness database.
#
#   ./home_parity.sh
#
# A diff confined to an app-generated book's displayname is EXPECTED, not a
# regression: the contactsinteraction "Recently contacted" string lives in the
# contactsinteraction l10n tree, which the sidecar does not ship, so it falls
# back to the English source while PHP localises it (declared deviation
# contactsinteraction-php). Group-restricted enabling is likewise declared
# (contactsinteraction-group-enablement). See tests/deviations.toml.
#
# Evidence is written to state/evidence/home-parity.txt.
set -uo pipefail

LOCAL_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=lib.sh
. "$LOCAL_DIR/lib.sh"
load_env

mkdir -p "$EVIDENCE_DIR"
EVIDENCE_FILE="$EVIDENCE_DIR/home-parity.txt"
: >"$EVIDENCE_FILE"
exec > >(tee -a "$EVIDENCE_FILE") 2>&1

CURLRC="$STATE_DIR/curlrc"
HOME_PATH="/remote.php/dav/addressbooks/users/alice/"

ALLPROP='<?xml version="1.0"?>
<d:propfind xmlns:d="DAV:"><d:allprop/></d:propfind>'

sec() { printf '\n===== %s =====\n' "$*"; }

sec "preconditions"
wait_for_nextcloud >/dev/null
wait_for_sidecar
echo "sidecar: $(curl -s "$SIDECAR_URL/healthz" | head -c 200)"

sec "seed the app-generated address books"
# The system address book row the sidecar's synthetic node is derived from.
q "INSERT INTO oc_addressbooks (principaluri, uri, displayname, synctoken)
   SELECT 'principals/system/system', 'system', 'System Book', 304
   WHERE NOT EXISTS (SELECT 1 FROM oc_addressbooks
                     WHERE principaluri='principals/system/system' AND uri='system')" >/dev/null
# contactsinteraction enabled instance-wide (the recent book's gate) and a
# recent contact for alice so getctag/getlastmodified have a source value. The
# app may be absent on a minimal harness; the guarded inserts degrade cleanly.
occ app:enable contactsinteraction >/dev/null 2>&1 || true
q "INSERT INTO oc_appconfig (appid, configkey, configvalue)
   SELECT 'contactsinteraction', 'enabled', 'yes'
   WHERE NOT EXISTS (SELECT 1 FROM oc_appconfig
                     WHERE appid='contactsinteraction' AND configkey='enabled')" >/dev/null
q "UPDATE oc_appconfig SET configvalue='yes'
   WHERE appid='contactsinteraction' AND configkey='enabled'" >/dev/null
q "DELETE FROM oc_recent_contact WHERE actor_uid='alice'" >/dev/null 2>&1 || true
q "INSERT INTO oc_recent_contact (actor_uid, last_contact)
   VALUES ('alice', extract(epoch from now())::bigint)" >/dev/null 2>&1 || true
echo "seeded system row, contactsinteraction=enabled, recent contact for alice"

PARITY_OK=1

# run_case NAME PATH PROPS DEPTH
run_case() {
	local name="$1" path="$2" props="$3" depth="$4"
	local php_xml="$STATE_DIR/php-home-$name.xml"
	local side_xml="$STATE_DIR/sidecar-home-$name.xml"

	sec "$name: PHP PROPFIND"
	printf '%s' "$props" >"$STATE_DIR/pf-home-$name.xml"
	local php_out php_code
	php_out=$(curl -s -K "$CURLRC" -X PROPFIND -H "Depth: $depth" \
		-H 'Content-Type: application/xml; charset=utf-8' \
		--data-binary @"$STATE_DIR/pf-home-$name.xml" \
		-o "$php_xml" -w '%{http_code} %{time_total}' "$NC_URL$path")
	php_code=${php_out%% *}
	echo "php: status=$php_code time=${php_out##* }s size=$(wc -c <"$php_xml") bytes"

	sec "$name: sidecar PROPFIND"
	# The sidecar only serves the app-password fast path; a fresh last_check
	# keeps it from delegating the request to PHP.
	q "UPDATE oc_authtoken SET last_check = extract(epoch from now())::bigint WHERE uid='alice'" >/dev/null
	local side_out side_code
	side_out=$(curl -s -K "$CURLRC" -X PROPFIND -H "Depth: $depth" \
		-H 'Content-Type: application/xml; charset=utf-8' \
		--data-binary @"$STATE_DIR/pf-home-$name.xml" \
		-o "$side_xml" -w '%{http_code} %{time_total}' "$SIDECAR_URL$path")
	side_code=${side_out%% *}
	echo "sidecar: status=$side_code time=${side_out##* }s size=$(wc -c <"$side_xml") bytes"

	if [ "$side_code" != "207" ]; then
		echo "RESULT|HOME-PARITY-$name|FAIL|sidecar returned $side_code (expected 207)"
		PARITY_OK=0
		return
	fi

	python3 "$LOCAL_DIR/canonicalize_propfind.py" "$php_xml" \
		2>"$STATE_DIR/php-home-$name.count" >"$STATE_DIR/php-home-$name.canon"
	python3 "$LOCAL_DIR/canonicalize_propfind.py" "$side_xml" \
		2>"$STATE_DIR/sidecar-home-$name.count" >"$STATE_DIR/sidecar-home-$name.canon"
	echo "PHP     $(cat "$STATE_DIR/php-home-$name.count")"
	echo "sidecar $(cat "$STATE_DIR/sidecar-home-$name.count")"

	sec "$name: diff"
	if diff -u "$STATE_DIR/php-home-$name.canon" "$STATE_DIR/sidecar-home-$name.canon" \
		>"$STATE_DIR/home-$name.diff"; then
		echo "RESULT|HOME-PARITY-$name|PASS|canonical responses are identical"
		echo "PARITY($name): identical canonical responses"
	else
		echo "RESULT|HOME-PARITY-$name|FAIL|canonical responses differ"
		echo "PARITY($name): DIFFERENT ($(wc -l <"$STATE_DIR/home-$name.diff") diff lines)"
		head -40 "$STATE_DIR/home-$name.diff"
		PARITY_OK=0
	fi
}

run_case home-d1-allprop "$HOME_PATH" "$ALLPROP" 1
run_case home-d0-allprop "$HOME_PATH" "$ALLPROP" 0
run_case home-noslash-d1-allprop "${HOME_PATH%/}" "$ALLPROP" 1

echo
echo "evidence: $EVIDENCE_FILE"
[ "$PARITY_OK" = 1 ]