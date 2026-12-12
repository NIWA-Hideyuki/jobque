# jobque Python SDK

Standard-library client for the jobque HTTP API (jobque 0.14+).

```sh
cd sdk/python
python3 -m pip install -e .
```

The daemon must expose the API:

```sh
jobqd ... --http-listen 127.0.0.1:8765 --api-token-file ~/.config/jobque/tokens.json
```

`tokens.json` (mode 0600):

```json
[
  {"name": "ci", "token": "replace-with-a-long-random-token", "role": "submit"},
  {"name": "dash", "token": "another-long-random-token", "role": "view"}
]
```

Roles: `view` (GET), `submit` (GET + submit/rerun/cancel own jobs), `admin`
(everything, including jobs submitted by other users).

```python
from jobque_sdk import Client

with open("/etc/jobque/token") as f:
    token = f.read().strip()
jq = Client("http://127.0.0.1:8765", token=token)

ids = jq.submit_file("job.yaml")
job = jq.wait(ids[0], timeout=3600)
print(job["state"], job["exit_status"])
```

The client raises `JobqueError` with `.status` and `.body` for HTTP errors.
