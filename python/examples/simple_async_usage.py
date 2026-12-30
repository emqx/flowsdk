"""
Simple example showing minimal FlowMqttClient usage.

This demonstrates the most basic async MQTT client usage pattern.
"""

import asyncio
import secrets
from flowsdk import FlowMqttClient


async def main():
    # broker.emqx.io gives each username its own topic space. Use this
    # username in every client that should exchange messages with this one.
    username = f"emqx-{secrets.token_hex(8)}"
    print(f"Username: {username}")

    # Create and connect
    client = FlowMqttClient(
        "simple_client",
        username=username,
        on_message=lambda topic, payload, qos: print(f"📨 {topic}: {payload}")
    )
    
    await client.connect("broker.emqx.io", 1883)
    subscription = await client.subscribe("test/#", 1)
    subscription.raise_for_status()
    await client.publish("test/hello", b"Hello World!", 1)
    
    # Keep running to receive messages
    await asyncio.sleep(5)
    await client.disconnect()


if __name__ == "__main__":
    asyncio.run(main())
