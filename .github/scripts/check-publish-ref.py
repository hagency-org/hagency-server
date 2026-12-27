#!/usr/bin/env python3
"""Check the selected moving branch before publishing its image aliases."""

import json
import os
from pathlib import Path
import re
import sys
from urllib.error import URLError
from urllib.request import Request, urlopen


def fetch_branch_ref(api_url, repository, branch, token):
    url = f"{api_url.rstrip('/')}/repos/{repository}/git/ref/heads/{branch}"
    request = Request(
        url,
        method="GET",
        headers={
            "Accept": "application/vnd.github+json",
            "Authorization": f"Bearer {token}",
            "User-Agent": "hagency-server-publish-guard",
            "X-GitHub-Api-Version": "2022-11-28",
        },
    )
    try:
        with urlopen(request, timeout=30) as response:
            if response.status != 200:
                raise ValueError("branch ref lookup failed")
            return json.loads(response.read().decode("utf-8"))
    except (URLError, OSError, UnicodeDecodeError, json.JSONDecodeError):
        # Do not echo transport or CLI details: auth headers/debug output may be sensitive.
        raise ValueError("branch ref lookup failed") from None


def main():
    try:
        output = Path(os.environ["GITHUB_OUTPUT"])
        # Leave a closed gate even when the lookup or response validation fails.
        with output.open("a") as stream:
            stream.write("publish=false\n")
        ref = os.environ["GITHUB_REF"]
        revision = os.environ["GITHUB_SHA"]
        repository = os.environ["GITHUB_REPOSITORY"]
        if not re.fullmatch(r"refs/(?:heads|tags)/[^\s]+", ref):
            raise ValueError("invalid publication ref")
        if not re.fullmatch(r"[0-9a-f]{40}", revision):
            raise ValueError("invalid publication revision")
        if not re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", repository):
            raise ValueError("invalid publication repository")

        publish = True
        if ref in ("refs/heads/main", "refs/heads/next"):
            branch = ref.removeprefix("refs/heads/")
            token = os.environ.get("GH_TOKEN", "").strip()
            if not token:
                raise ValueError("missing publication lookup token")
            api_url = os.environ.get("GITHUB_API_URL", "https://api.github.com").strip()
            if not (api_url.startswith("https://") or api_url.startswith("http://127.0.0.1:")):
                raise ValueError("invalid publication API URL")
            payload = fetch_branch_ref(api_url, repository, branch, token)
            if not isinstance(payload, dict) or payload.get("ref") != ref:
                raise ValueError("branch ref lookup returned an unexpected ref")
            target = payload.get("object")
            if (
                not isinstance(target, dict)
                or target.get("type") != "commit"
                or not isinstance(target.get("sha"), str)
                or not re.fullmatch(r"[0-9a-f]{40}", target["sha"])
            ):
                raise ValueError("branch ref lookup returned an invalid commit")
            publish = target["sha"] == revision

        with output.open("a") as stream:
            stream.write(f"publish={str(publish).lower()}\n")
        if publish:
            print(f"Publication allowed for {ref} at {revision}.")
        else:
            print(f"Skipping stale publication for {ref} at {revision}.")
        return 0
    except (KeyError, OSError, ValueError, TypeError) as error:
        print(f"Publication ref check failed: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
