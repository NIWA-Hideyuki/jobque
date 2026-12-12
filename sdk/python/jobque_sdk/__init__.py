"""Python SDK for the jobque HTTP API.

Standard library only. The API is disabled unless jobqd is started with
``--http-listen`` and ``--api-token-file``.

    from jobque_sdk import Client
    jq = Client("http://127.0.0.1:8765", token="...")
    ids = jq.submit_file("job.yaml")
    job = jq.wait(ids[0])
    print(job["state"], job["exit_status"])
"""

from .client import Client, JobqueError, TERMINAL_STATES

__all__ = ["Client", "JobqueError", "TERMINAL_STATES"]
__version__ = "0.14.0"
