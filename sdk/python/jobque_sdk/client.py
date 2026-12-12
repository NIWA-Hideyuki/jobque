"""HTTP client for jobque. Standard library only (urllib)."""

from __future__ import annotations

import json
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any, Iterable

TERMINAL_STATES = frozenset({"A", "C"})


class JobqueError(RuntimeError):
    """An API request failed. ``status`` is 0 for a transport error."""

    def __init__(self, message: str, status: int = 0, body: Any = None):
        super().__init__(message)
        self.status = status
        self.body = body


class Client:
    def __init__(self, base_url: str, token: str | None = None, timeout: float = 30.0):
        self.base_url = base_url.rstrip("/")
        self.token = token
        self.timeout = timeout

    # -- low level -----------------------------------------------------
    def _request(
        self,
        method: str,
        path: str,
        body: bytes | None = None,
        content_type: str = "application/yaml",
        auth: bool = True,
    ) -> Any:
        headers = {"Accept": "application/json"}
        if body is not None:
            headers["Content-Type"] = content_type
        if auth and self.token:
            headers["Authorization"] = f"Bearer {self.token}"
        req = urllib.request.Request(
            self.base_url + path, data=body, headers=headers, method=method
        )
        try:
            with urllib.request.urlopen(req, timeout=self.timeout) as resp:
                raw = resp.read()
                if resp.headers.get_content_type() == "application/json":
                    return json.loads(raw.decode("utf-8") or "{}")
                return raw.decode("utf-8", "replace")
        except urllib.error.HTTPError as e:
            raw = e.read().decode("utf-8", "replace")
            try:
                parsed = json.loads(raw)
                message = parsed.get("error", raw)
            except ValueError:
                parsed = raw
                message = raw
            raise JobqueError(
                f"{method} {path}: HTTP {e.code}: {message}", e.code, parsed
            ) from None
        except urllib.error.URLError as e:
            raise JobqueError(f"{method} {path}: {e.reason}") from None

    @staticmethod
    def _query(**params: Any) -> str:
        clean = {k: v for k, v in params.items() if v is not None and v != ""}
        return ("?" + urllib.parse.urlencode(clean)) if clean else ""

    # -- API -----------------------------------------------------------
    def health(self) -> dict[str, Any]:
        """Unauthenticated liveness probe."""
        return self._request("GET", "/healthz", auth=False)

    def metrics(self) -> str:
        """Prometheus exposition text."""
        return self._request("GET", "/metrics")

    def submit_yaml(self, yaml_text: str, json_body: bool = False) -> list[str]:
        if json_body:
            body = json.dumps({"yaml": yaml_text}).encode("utf-8")
            result = self._request("POST", "/v1/jobs", body, "application/json")
        else:
            result = self._request("POST", "/v1/jobs", yaml_text.encode("utf-8"))
        return list(result["ids"])

    def submit_file(self, path: str | Path, **kwargs: Any) -> list[str]:
        return self.submit_yaml(Path(path).read_text(encoding="utf-8"), **kwargs)

    def list_jobs(
        self,
        state: str | Iterable[str] | None = None,
        job_class: str | None = None,
        owner: str | None = None,
        limit: int = 100,
    ) -> list[dict[str, Any]]:
        if state is not None and not isinstance(state, str):
            state = ",".join(state)
        query = self._query(state=state, **{"class": job_class}, owner=owner, limit=limit)
        return list(self._request("GET", "/v1/jobs" + query)["jobs"])

    def get(self, job_id: str) -> dict[str, Any]:
        return self._request("GET", "/v1/jobs/" + urllib.parse.quote(job_id, safe=""))

    def audit(self, job_id: str, limit: int = 200) -> list[dict[str, Any]]:
        query = self._query(limit=limit)
        return list(
            self._request(
                "GET", "/v1/jobs/" + urllib.parse.quote(job_id, safe="") + "/audit" + query
            )["audit"]
        )

    def cancel(self, job_id: str) -> dict[str, Any]:
        return self._request(
            "POST", "/v1/jobs/" + urllib.parse.quote(job_id, safe="") + "/cancel", b""
        )

    def rerun(self, job_id: str) -> dict[str, Any]:
        return self._request(
            "POST", "/v1/jobs/" + urllib.parse.quote(job_id, safe="") + "/rerun", b""
        )

    def queues(self) -> list[dict[str, Any]]:
        return list(self._request("GET", "/v1/queues")["queues"])

    def definitions(self) -> list[dict[str, Any]]:
        return list(self._request("GET", "/v1/definitions")["definitions"])

    def wait(
        self,
        job_id: str,
        timeout: float | None = 3600.0,
        poll: float = 1.0,
    ) -> dict[str, Any]:
        """Poll until the job is archived (or the timeout expires)."""
        deadline = None if timeout is None else time.monotonic() + timeout
        while True:
            job = self.get(job_id)
            if job["state"] in TERMINAL_STATES:
                return job
            if deadline is not None and time.monotonic() >= deadline:
                raise JobqueError(
                    f"job {job_id} did not finish in {timeout}s (state {job['state']})"
                )
            time.sleep(max(0.1, poll))
