"""Trace an OpenAI- or Ollama-compatible tool-calling agent."""

import json
import os

import rewind_ai
from openai import OpenAI

engine = rewind_ai.init_from_env()
# For local Ollama, set OPENAI_BASE_URL=http://localhost:11434/v1 and OPENAI_MODEL.
client = OpenAI(api_key=os.environ.get("OPENAI_API_KEY", "ollama"),
                base_url=os.environ.get("OPENAI_BASE_URL"))
tools = [{"type": "function", "function": {
    "name": "lookup_note", "description": "Look up a local research note.",
    "parameters": {"type": "object", "properties": {"topic": {"type": "string"}},
                   "required": ["topic"]}}}]


@rewind_ai.tool
def lookup_note(topic: str) -> str:
    """Return a local note for a topic."""
    return {"rewind-ai": "Rust WAL, deterministic replay, Python guardrails."}.get(
        topic.lower(), "No local note found.")


@rewind_ai.trace(max_budget_usd=1.0)
def research_agent(question: str) -> str:
    response = client.chat.completions.create(
        model=os.environ.get("OPENAI_MODEL", "gpt-4o-mini"),
        messages=[{"role": "user", "content": question}], tools=tools)
    message = response.choices[0].message
    if not message.tool_calls:
        return message.content or ""
    call = message.tool_calls[0]
    result = lookup_note(**json.loads(call.function.arguments))
    answer = client.chat.completions.create(
        model=os.environ.get("OPENAI_MODEL", "gpt-4o-mini"),
        messages=[{"role": "user", "content": question},
                  message.model_dump(exclude_none=True),
                  {"role": "tool", "tool_call_id": call.id, "content": result}])
    return answer.choices[0].message.content or ""


if __name__ == "__main__":
    print(research_agent("Research rewind-ai and use lookup_note if useful."))
    engine.flush()
