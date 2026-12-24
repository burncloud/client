"""Optional SDK smoke tests against a running local instance. No remote keys needed."""

import importlib.metadata
import os
import time
from urllib.parse import urlparse

import anthropic
import openai
from openai import BadRequestError as OpenAIError
from openai import OpenAI

# ollama-python constructs a default HTTP client at import. This test only
# connects to loopback and must not use a system proxy or require proxy extras.
for key in list(os.environ):
    if key.lower() in {"http_proxy", "https_proxy", "all_proxy"}:
        os.environ.pop(key)
import ollama

print(
    "sdk",
    openai.__version__,
    anthropic.__version__,
    importlib.metadata.version("ollama"),
)
base = os.environ.get("BURNCLOUD_HOST", os.environ.get("OLAMA_HOST", "127.0.0.1:11434")).rstrip("/")
if "://" not in base:
    base = "http://" + base
if urlparse(base).hostname not in ("localhost", "127.0.0.1", "::1"):
    raise ValueError("SDK tests only run against a loopback address")
model = os.environ.get("SDK_MODEL", "smollm2:135m")
embedding_model = os.environ.get("SDK_EMBED_MODEL", "all-minilm")
prompt = "Once upon a time"
messages = [{"role": "user", "content": prompt}]
api = OpenAI(
    base_url=base + "/v1",
    api_key="test-local",
    max_retries=0,
    timeout=45,
    _strict_response_validation=True,
)
ant = anthropic.Anthropic(
    base_url=base,
    api_key="test-local",
    max_retries=0,
    timeout=45,
    _strict_response_validation=True,
)
client = ollama.Client(host=base, timeout=45, trust_env=False)


def stamp(*args):
    print(round(time.monotonic() - t0, 2), *args, flush=True)


t0 = time.monotonic()
assert any(m.model.split(":")[0] == model.split(":")[0] for m in client.list().models)
stamp("models", [m.id for m in api.models.list().data])
info = client.show(model)
stamp("info", info.capabilities)
gen = client.generate(
    model, prompt=prompt, options={"num_predict": 4, "temperature": 0, "num_thread": 1}
)
stamp("generate", gen.response, gen.eval_count)
assert gen.response
chat = client.chat(
    model,
    messages=messages,
    options={"num_predict": 4, "temperature": 0, "num_thread": 1},
)
stamp("chat", chat.message.content, chat.eval_count)
chat_stream = list(
    client.chat(
        model,
        messages=messages,
        stream=True,
        options={"num_predict": 4, "temperature": 0, "num_thread": 1},
    )
)
assert chat_stream[-1].done
assert "".join(c.message.content for c in chat_stream) == chat.message.content
stamp("ollama streaming ok", chat_stream[-1].done_reason)
r = api.responses.create(model=model, input=prompt, max_output_tokens=4, temperature=0)
assert r.output_text
stamp("response", r.output_text, r.status, r.usage.total_tokens)
events = list(
    api.responses.create(
        model=model, input=messages, max_output_tokens=4, temperature=0, stream=True
    )
)
assert events[-1].type in ("response.completed", "response.incomplete")
assert (
    "".join(e.delta for e in events if e.type == "response.output_text.delta")
    == r.output_text
)
stamp("response stream", [x.type for x in events])
m = ant.messages.create(model=model, max_tokens=4, messages=messages)
assert m.content[0].text
stamp("anthropic", m.content[0].text, m.stop_reason, m.usage)
with ant.messages.stream(model=model, max_tokens=4, messages=messages) as stream:
    text = "".join(stream.text_stream)
    final = stream.get_final_message()
    stamp("anthropic stream", text, final.stop_reason, final.usage)
    assert text and text == final.content[0].text
try:
    api.responses.create(model=model, input=prompt, previous_response_id="resp_abc")
except OpenAIError as e:
    stamp("state rejected", e.status_code)
else:
    raise AssertionError("state accepted")
try:
    ant.messages.create(
        model=model,
        max_tokens=4,
        messages=messages,
        tools=[{"name": "foo", "input_schema": {"type": "object"}}],
    )
except anthropic.BadRequestError as e:
    stamp("tools rejected", e.status_code)
else:
    raise AssertionError("tools accepted")
chat = api.chat.completions.create(
    model=model, messages=messages, temperature=0, max_tokens=4
)
assert chat.choices[0].message.content
stamp("openai chat", chat.choices[0].message.content)
events = list(
    api.chat.completions.create(
        model=model,
        messages=messages,
        temperature=0,
        max_tokens=4,
        stream=True,
        stream_options={"include_usage": True},
    )
)
stamp("openai stream", len(events), events[-1].usage.total_tokens)
assert (
    "".join(e.choices[0].delta.content or "" for e in events if e.choices)
    == chat.choices[0].message.content
)
text = api.completions.create(model=model, prompt=prompt, max_tokens=4, temperature=0)
stamp("openai text", text.choices[0].text)
ordinary = OpenAI(
    base_url=base + "/v1",
    api_key="local-test",
    max_retries=0,
    timeout=45,
)
normal = ordinary.embeddings.create(model=embedding_model, input=["hello", "world"])
stamp(
    "ordinary openai default embeddings",
    len(normal.data),
    len(normal.data[0].embedding),
)
assert len(normal.data[0].embedding) == 384
e = api.embeddings.create(
    model=embedding_model, input=["hello", "world"], encoding_format="float"
)
assert (
    max(abs(x - y) for x, y in zip(normal.data[0].embedding, e.data[0].embedding))
    < 1e-5
)
stamp("openai embeddings", len(e.data), len(e.data[0].embedding))
assert len(e.data[0].embedding) == 384
em = client.embed(model=embedding_model, input="hello")
stamp("ollama embedding", len(em.embeddings[0]))
assert len(em.embeddings[0]) == 384
stamp("ALL PASSED")
