"""
Real-world OpenAI Agent Time-Travel Debugging with rewind-ai-runtime.
1. Install:    pip install rewind-ai-runtime openai
2. Run live:   OPENAI_API_KEY=sk-... python examples/openai_agent_rewind.py
3. Inspect:    rewind inspect <RUN_ID>
4. Fork & Fix: rewind replay <RUN_ID> --fork-step 1 --override '{"action":"search_docs","query":"rewind-ai rust wal"}' --cmd "python examples/openai_agent_rewind.py"
"""

import json
import os
from openai import OpenAI
from rewind_ai import trace, wrap_llm

client = wrap_llm(OpenAI(api_key=os.getenv("OPENAI_API_KEY", "demo-key")))


@trace(name="plan_research")
def plan_step(user_goal: str) -> str:
    response = client.chat.completions.create(
        model="gpt-4o-mini",
        messages=[
            {"role": "system", "content": "Return JSON with keys: action, query."},
            {"role": "user", "content": user_goal},
        ],
    )
    return response.choices[0].message.content


@trace(name="execute_tool")
def execute_step(plan_json: str) -> dict:
    data = json.loads(plan_json)
    if data.get("action") != "search_docs":
        raise ValueError(f"Invalid tool action hallucinated by LLM: {data.get('action')}")
    return {"status": "success", "results": [f"Found docs for: {data.get('query')}"]}


def main():
    goal = "Find architecture docs for rewind-ai"
    plan = plan_step(goal)
    print(f"[Step 1 Plan]: {plan}")
    result = execute_step(plan)
    print(f"[Final Result]: {result}")


if __name__ == "__main__":
    main()
