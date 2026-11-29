"""Run with the Rewind SDK installed; no external API key or service is used."""

import json
import os

import rewind_ai


def mocked_research_llm(prompt, *, model="local-mock", temperature=0):
    del model, temperature
    if "summarize the sources" in prompt:
        return '{"summary": "The sources agree.", "citations": ['
    if "write a recovered summary" in prompt:
        return '{"summary": "Recovered summary", "citations": ["source-a", "source-b"]}'
    if "find sources" in prompt:
        return '{"sources": ["source-a", "source-b"]}'
    return '{"notes": "Research complete"}'


def main():
    engine = rewind_ai.init_from_env()
    llm = rewind_ai.wrap_llm(mocked_research_llm, model="local-mock", engine=engine)
    replaying = os.environ.get("REWIND_MODE", "").upper() == "REPLAY"
    print(f"run_id={engine.run_id()}")
    print(f"mode={'REPLAY' if replaying else 'LIVE'}")

    first = llm("find sources for the research question")
    second = llm(f"extract key findings from {first}")
    print(f"research notes: {second}")

    if replaying:
        final_prompt = "write a recovered summary from the research notes"
    else:
        final_prompt = "summarize the sources as strict JSON"

    raw_final = llm(final_prompt)
    try:
        final = json.loads(raw_final) if isinstance(raw_final, str) else raw_final
    except (json.JSONDecodeError, TypeError) as error:
        engine.flush()
        print(f"agent failed on step 2: invalid JSON ({error.msg})")
        print("Replay with --fork-step 2 and a valid --override JSON payload.")
        return 1

    engine.flush()
    print(f"final result: {json.dumps(final, sort_keys=True)}")
    if replaying:
        print("replay completed; cached prefix and fork override avoided the mock LLM.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
