#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Nextcloud GmbH and Nextcloud contributors
# SPDX-License-Identifier: AGPL-3.0-or-later
"""Compare a PHP and a sidecar address-book HOME PROPFIND by DECLARED
property sets.

The raw `allprop` bodies differ by design (`allprop-curated` deviation: the
sidecar answers allprop/propname from a curated per-node table, PHP from its
own expansion), so a raw allprop diff can never pass and is kept out of the
gate entirely. This comparator checks what the parity claim actually is, for
the property set the clients really send (the union of the requests captured
in tests/captures/ab-home/home-davx5-d1.xml and home-tbird-d1.xml):

  1. both sides list the same hrefs;
  2. per href, the same set of property names answered 200 and the same set
     answered 404 — the DECLARED property sets, which is what clients
     negotiate against;
  3. the values of those properties, except where a declared deviation
     covers the difference:
       - {DAV:}displayname and {carddav}addressbook-description on the two
         app-generated books: the sidecar falls back to the English source
         string when it cannot read the app's l10n tree, while PHP
         localises (`contactsinteraction-php`);
       - ordering of every multi-valued property is normalised away by the
         canonical form below (children and attributes sorted), which also
         covers the `groups-sorted` deviation for {oc}groups.

Usage: compare_home_listing.py PHP_XML SIDECAR_XML
Exit status: 0 when the declared sets match, 1 otherwise.
"""

import sys
import xml.etree.ElementTree as ET

DAV = "{DAV:}"
CARD = "{urn:ietf:params:xml:ns:carddav}"

GENERATED_MARKERS = (
    "z-server-generated--system",
    "z-app-generated--contactsinteraction--recent",
)
# Property values whose difference is a declared deviation: not compared.
SKIP_VALUES = {DAV + "displayname", CARD + "addressbook-description"}


def is_generated(href: str) -> bool:
    return any(marker in href for marker in GENERATED_MARKERS)


def canonical(element) -> str:
    """A stable string for an XML element: attributes and children sorted,
    so property value order never produces a false diff."""
    attributes = tuple(sorted((key, value) for key, value in element.attrib.items()))
    children = tuple(sorted((child.tag, canonical(child)) for child in element))
    text = (element.text or "").strip()
    return f"({element.tag}{attributes}{text!r}{children})"


def parse(path: str) -> dict:
    """href -> (200 names, 404 names, {name: canonical value})."""
    tree = ET.parse(path)
    out = {}
    for response in tree.getroot():
        if response.tag != DAV + "response":
            continue
        href = (response.findtext(DAV + "href") or "").strip()
        ok, missing, values = set(), set(), {}
        for propstat in response.findall(DAV + "propstat"):
            status = propstat.findtext(DAV + "status") or ""
            prop = propstat.find(DAV + "prop")
            if prop is None:
                continue
            target = ok if "200" in status else missing
            for child in prop:
                target.add(child.tag)
                values[child.tag] = canonical(child)
        out[href] = (ok, missing, values)
    return out


def main() -> int:
    if len(sys.argv) != 3:
        print(__doc__, file=sys.stderr)
        return 2
    php, side = parse(sys.argv[1]), parse(sys.argv[2])
    problems = []
    if set(php) != set(side):
        problems.append(
            "href sets differ:\n"
            f"  php-only:     {sorted(set(php) - set(side))}\n"
            f"  sidecar-only: {sorted(set(side) - set(php))}"
        )
    for href in sorted(set(php) & set(side)):
        php_ok, php_missing, php_values = php[href]
        side_ok, side_missing, side_values = side[href]
        if php_ok != side_ok:
            problems.append(
                f"{href}: 200 property sets differ:\n"
                f"  php-only:     {sorted(php_ok - side_ok)}\n"
                f"  sidecar-only: {sorted(side_ok - php_ok)}"
            )
        if php_missing != side_missing:
            problems.append(
                f"{href}: 404 property sets differ:\n"
                f"  php-only:     {sorted(php_missing - side_missing)}\n"
                f"  sidecar-only: {sorted(side_missing - php_missing)}"
            )
        for name in sorted(php_ok & side_ok):
            if is_generated(href) and name in SKIP_VALUES:
                continue  # declared l10n fallback, not a parity claim
            if php_values.get(name) != side_values.get(name):
                problems.append(
                    f"{href}: {name} value differs:\n"
                    f"  php:     {php_values.get(name)}\n"
                    f"  sidecar: {side_values.get(name)}"
                )
    if problems:
        print("DECLARED PROPERTY SETS DIFFER:")
        for problem in problems:
            print("  " + problem.replace("\n", "\n  "))
        return 1
    print(f"declared property sets match ({len(php)} hrefs)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
