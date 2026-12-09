#!/usr/bin/env python3
"""Small GitHub REST/GraphQL client shared by release automation scripts."""
from __future__ import annotations

import http.client
import json
import os
from typing import Any
from urllib import error, request

API_ACCEPT = "application/vnd.github+json"
DEFAULT_API_ROOT = "https://api.github.com"
DEFAULT_USER_AGENT = "tavily-hikari-release-automation"


class GitHubApiError(RuntimeError):
    def __init__(self, status: int, message: str) -> None:
        super().__init__(f"GitHub API {status}: {message}")
        self.status = status
        self.message = message


class GitHubApi:
    def __init__(
        self,
        token: str | None = None,
        api_root: str | None = None,
        user_agent: str = DEFAULT_USER_AGENT,
        timeout: float = 30.0,
    ) -> None:
        self.token = token or os.environ.get("GITHUB_TOKEN", "")
        self.api_root = (api_root or os.environ.get("GITHUB_API_URL") or DEFAULT_API_ROOT).rstrip("/")
        self.user_agent = user_agent
        self.timeout = timeout

    def request_text(
        self,
        method: str,
        path: str,
        *,
        payload: dict[str, Any] | None = None,
        accept: str = API_ACCEPT,
        allow_404: bool = False,
    ) -> str | None:
        url = path if path.startswith("http") else f"{self.api_root}{path}"
        data = None
        if payload is not None:
            data = json.dumps(payload).encode("utf-8")
        headers = {
            "Accept": accept,
            "User-Agent": self.user_agent,
            "X-GitHub-Api-Version": "2022-11-28",
        }
        if self.token:
            headers["Authorization"] = f"Bearer {self.token}"
        if payload is not None:
            headers["Content-Type"] = "application/json"
        req = request.Request(url, data=data, method=method, headers=headers)
        try:
            with request.urlopen(req, timeout=self.timeout) as response:
                return response.read().decode("utf-8", errors="replace")
        except error.HTTPError as exc:
            body = exc.read().decode("utf-8", errors="replace")
            if allow_404 and exc.code == 404:
                return None
            raise GitHubApiError(exc.code, body) from exc
        except (error.URLError, http.client.HTTPException) as exc:
            raise GitHubApiError(0, f"{method} {url}: {exc}") from exc

    def request_json(
        self,
        method: str,
        path: str,
        *,
        payload: dict[str, Any] | None = None,
        accept: str = API_ACCEPT,
        allow_404: bool = False,
    ) -> Any:
        text = self.request_text(
            method,
            path,
            payload=payload,
            accept=accept,
            allow_404=allow_404,
        )
        if text is None:
            return None
        try:
            return json.loads(text)
        except json.JSONDecodeError as exc:
            raise GitHubApiError(0, f"invalid JSON response from {path}: {exc}") from exc

    def graphql(self, query: str, variables: dict[str, Any] | None = None) -> dict[str, Any]:
        payload: dict[str, Any] = {"query": query}
        if variables is not None:
            payload["variables"] = variables
        result = self.request_json("POST", "/graphql", payload=payload)
        if not isinstance(result, dict):
            raise GitHubApiError(0, "invalid GraphQL response")
        errors = result.get("errors")
        if errors:
            raise GitHubApiError(0, json.dumps(errors, sort_keys=True))
        data = result.get("data")
        if not isinstance(data, dict):
            raise GitHubApiError(0, "GraphQL response has no data")
        return data
