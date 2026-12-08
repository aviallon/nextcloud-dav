#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Nextcloud GmbH and Nextcloud contributors
# SPDX-License-Identifier: AGPL-3.0-or-later
#
# Differential check: the sidecar's native address-book HOME listing against
# PHP's, on the disposable Nextcloud harness.
#
# PROPFIND on /remote.php/dav/addressbooks/users/alice/ (with and without a
# trailing slash), Depth 0 and Depth 1. Depth 1 is the interesting one: the
# home node, alice's owned book, the book shared from bob, and the two
# app-generated collections that PHP serves from plugins and the sidecar
# now synthesises natively:
#   z-server-generated--system
#   z-app-generated--contactsinteraction--recent
#
# THE COMPARISON IS BY DECLARED PROPERTY SET, NOT RAW ALLPROP.
# The `allprop-curated` deviation declares that allprop/propname bodies
# differ by design (the sidecar answers them from a curated per-node table),
# so a raw allprop diff can never pass and allprop is kept out of the gate
# entirely. Instead each case requests the property set the clients really
# send — the union of the requests captured in
# tests/captures/ab-home/home-davx5-d1.xml and home-tbird-d1.xml — and
# compare_home_listing.py checks, per href:
#   * the same set of properties answered 200 and the same set answered 404
#     (the declared property sets clients negotiate against), and
#   * the property values, with two declared tolerances:
#       - ordering of multi-valued properties is normalised away (covers
#         `groups-sorted`);
#       - {DAV:}displayname and {carddav}addressbook-description on the two
#         app-generated books are not compared: the sidecar falls back to
#         the English source string when it cannot read the app's l10n tree
#         while PHP localises it (`contactsinteraction-php`).
# The synthetic nodes' own properties (getctag, read-only, report set,
# privileges, sync properties) ARE compared — they come from the same
# database rows on both sides.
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

# The declared property set: the union of the properties the two captured
# clients (DAVx5, Thunderbird) actually requested — every property that
# appears in a 200 or 404 propstat of home-davx5-d1.xml / home-tbird-d1.xml.
DECLARED_PROPS='<?xml version="1.0"?>
<d:propfind xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns"
            xmlns:card="urn:ietf:params:xml:ns:carddav"
            xmlns:cs="http://calendarserver.org/ns/"
            xmlns:s="http://sabredav.org/ns">
  <d:prop>
    <d:resourcetype/><d:displayname/><d:owner/>
    <d:supported-report-set/><d:current-user-privilege-set/>
    <d:sync-token/><d:getlastmodified/><d:getetag/>
    <d:getcontenttype/><d:getcontentlength/>
    <cs:getctag/><s:sync-token/>
    <oc:groups/><oc:owner-id/><oc:resource-type/><oc:sharee/>
    <card:addressbook-description/><card:max-resource-size/>
    <card:supported-address-data/><card:supported-collation-set/>
  </d:prop>
</d:propfind>'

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
# contactsinteraction enabled instance-wide (the recent book's gate: any
# `enabled` value that is not 'no', matching AppManager::getEnabledAppsValues)
# and a recent contact for alice so getctag/getlastmodified have a source
# value. The app may be absent on a minimal harness; the guarded inserts
# degrade cleanly.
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

	python3 "$LOCAL_DIR/compare_home_listing.py" "$php_xml" "$side_xml" \
		>"$STATE_DIR/home-$name.compare" 2>&1
	local compare_rc=$?
	cat "$STATE_DIR/home-$name.compare"
	if [ "$compare_rc" -eq 0 ]; then
		echo "RESULT|HOME-PARITY-$name|PASS|declared property sets and values match"
		echo "PARITY($name): declared property sets match"
	else
		echo "RESULT|HOME-PARITY-$name|FAIL|declared property sets differ"
		echo "PARITY($name): DIFFERENT (see $STATE_DIR/home-$name.compare)"
		PARITY_OK=0
	fi
}

run_case home-d1 "$HOME_PATH" "$DECLARED_PROPS" 1
run_case home-d0 "$HOME_PATH" "$DECLARED_PROPS" 0
run_case home-noslash-d1 "${HOME_PATH%/}" "$DECLARED_PROPS" 1

echo
echo "evidence: $EVIDENCE_FILE"
[ "$PARITY_OK" = 1 ]
