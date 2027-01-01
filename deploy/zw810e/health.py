import json
import os
from pathlib import Path
from urllib.request import ProxyHandler, Request, build_opener

client = build_opener(ProxyHandler({}))
vllm_state_file = Path(os.environ.get("NEBULA_VLLM_HEALTH_FILE", "/run/nebula-vllm-health.json"))

if vllm_state_file.is_file():
    try:
        info = json.loads(vllm_state_file.read_text())
        engine_url = info["engine_url"].rstrip("/")
        gateway_url = info["gateway_url"].rstrip("/")
        model = info["model"]
        headers = {}
        api_key = info.get("api_key")
        if api_key:
            headers["Authorization"] = f"Bearer {api_key}"
        with client.open(f"{engine_url}/ready", timeout=2):
            pass
        req = Request(f"{gateway_url}/v1/models", headers=headers)
        with client.open(req, timeout=2) as response:
            registered = any(m["id"] == model for m in json.load(response)["data"])
    except (OSError, ValueError, KeyError, TypeError):
        registered = False
    raise SystemExit(0 if registered else 1)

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
