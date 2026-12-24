import json
import os
from pathlib import Path
from urllib.request import ProxyHandler, Request, build_opener

client = build_opener(ProxyHandler({}))
request = Request("http://127.0.0.1:8081/v1/models",
                  headers={"Authorization": "Bearer " + Path("/run/nebula-health-token").read_text()})
try:
    with client.open("http://127.0.0.1:8000/ready", timeout=2):
        pass
    with client.open(request, timeout=2) as response:
        registered = any(m["id"] == os.environ["MODEL_UID"] for m in json.load(response)["data"])
except (OSError, ValueError, KeyError, TypeError):
    registered = False
raise SystemExit(0 if registered else 1)
