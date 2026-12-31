# Python dependency inventory

`requirements.lock` pins the following wheels. Keep the installed `.dist-info`
directories with the helper. They include license and notice files, including
the vendored llhttp license in aiohttp. `types-certifi` ships its declaration
in wheel metadata. Its Apache 2.0 terms are included in the Modal license text.

The helper uses the repository MIT license. A standalone installation
uses the controller's Python. The optional Modal distribution includes
[CPython 3.12.16](https://github.com/astral-sh/python-build-standalone/releases/tag/20261215)
from Astral's python-build-standalone. The installer pins the full archive
hash per platform. Keep `python/PYTHON.json` and `python/licenses/` under
`lib/aw-gateway/modal/` with the interpreter and its linked libraries.

| Package | Version | Declared license |
| --- | --- | --- |
| [aiohappyeyeballs](https://pypi.org/project/aiohappyeyeballs/2.7.1/) | 2.7.1 | PSF-2.0 |
| [aiohttp](https://pypi.org/project/aiohttp/3.14.5/) | 3.14.5 | Apache-2.0 AND MIT |
| [aiohttp-socks](https://pypi.org/project/aiohttp-socks/0.12.0/) | 0.12.0 | Apache-2.0 |
| [aiosignal](https://pypi.org/project/aiosignal/1.4.0/) | 1.4.0 | Apache-2.0 |
| [anyio](https://pypi.org/project/anyio/4.17.0/) | 4.17.0 | MIT |
| [attrs](https://pypi.org/project/attrs/26.1.0/) | 26.1.0 | MIT |
| [cbor2](https://pypi.org/project/cbor2/6.3.0/) | 6.3.0 | MIT |
| [certifi](https://pypi.org/project/certifi/2026.11.20/) | 2026.11.20 | MPL-2.0 |
| [click](https://pypi.org/project/click/8.5.1/) | 8.5.1 | BSD-3-Clause |
| [frozenlist](https://pypi.org/project/frozenlist/1.8.0/) | 1.8.0 | Apache-2.0 |
| [grpclib](https://pypi.org/project/grpclib/0.4.9/) | 0.4.9 | BSD-3-Clause |
| [h2](https://pypi.org/project/h2/4.4.1/) | 4.4.1 | MIT |
| [hpack](https://pypi.org/project/hpack/4.2.0/) | 4.2.0 | MIT |
| [hyperframe](https://pypi.org/project/hyperframe/6.2.1/) | 6.2.1 | MIT |
| [idna](https://pypi.org/project/idna/3.22/) | 3.22 | BSD-3-Clause |
| [markdown-it-py](https://pypi.org/project/markdown-it-py/4.4.0/) | 4.4.0 | MIT |
| [mdurl](https://pypi.org/project/mdurl/0.1.2/) | 0.1.2 | MIT |
| [modal](https://pypi.org/project/modal/1.7.1/) | 1.7.1 | Apache-2.0 |
| [multidict](https://pypi.org/project/multidict/7.3.0/) | 7.3.0 | Apache-2.0 |
| [propcache](https://pypi.org/project/propcache/0.5.4/) | 0.5.4 | Apache-2.0 |
| [protobuf](https://pypi.org/project/protobuf/7.37.1/) | 7.37.1 | BSD-3-Clause |
| [pygments](https://pypi.org/project/pygments/2.21.1/) | 2.21.1 | BSD-2-Clause |
| [python-socks](https://pypi.org/project/python-socks/3.2.2/) | 3.2.2 | Apache-2.0 |
| [rich](https://pypi.org/project/rich/15.0.0/) | 15.0.0 | MIT |
| [synchronicity](https://pypi.org/project/synchronicity/0.12.7/) | 0.12.7 | Apache-2.0 |
| [types-certifi](https://pypi.org/project/types-certifi/2021.10.8.3/) | 2021.10.8.3 | Apache-2.0 |
| [typing-extensions](https://pypi.org/project/typing-extensions/4.16.0/) | 4.16.0 | PSF-2.0 |
| [watchfiles](https://pypi.org/project/watchfiles/1.3.0/) | 1.3.0 | MIT |
| [yarl](https://pypi.org/project/yarl/1.25.1/) | 1.25.1 | Apache-2.0 |
