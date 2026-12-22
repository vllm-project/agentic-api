"""Clear every discovered dedicated Dynamo worker through its native admin RPC.

Run in the worker's runtime environment (and discovery namespace), not on a shared
production deployment. This is a benchmark client, not an engine source patch.
"""
import argparse
import asyncio
import json

from dynamo.runtime import DistributedRuntime


async def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--endpoint", default="dynamo.backend.clear_kv_blocks")
    parser.add_argument("--discovery-backend", default="file")
    args = parser.parse_args()
    runtime = DistributedRuntime(asyncio.get_running_loop(), args.discovery_backend, "tcp")
    try:
        client = await runtime.endpoint(args.endpoint).client()
        await asyncio.wait_for(client.wait_for_instances(), 30)
        ids = client.instance_ids()
        if not ids:
            raise RuntimeError("No cache-reset workers discovered")
        results = []
        for instance in ids:
            stream = await client.direct({}, instance, annotated=False)
            replies = [reply async for reply in stream]
            if not replies or any(reply.get("status") != "success" for reply in replies):
                raise RuntimeError(f"Worker {instance} rejected reset: {replies}")
            results.append({"instance_id": instance, "replies": replies})
        if set(client.instance_ids()) != set(ids):
            raise RuntimeError("Worker membership changed during cache reset")
        print(json.dumps({"status": "success", "workers": results}))
    finally:
        runtime.shutdown()


if __name__ == "__main__":
    asyncio.run(asyncio.wait_for(main(), 90))
