#!/usr/bin/env python3
"""Validate reviewed OpenAPI contracts against current source; standard library only.

This is a static contract/drift guard, not a Rust compiler or full JSON Schema
validator. Router source hashes require deliberate re-review on routing changes;
route anchors and literal route inventory are checked separately. DTO property,
nullability, primitive/reference type and deny_unknown_fields checks are extracted
from Rust declarations. Supported examples are recursively schema-checked.
"""
import copy
import hashlib
import json
from pathlib import Path
import re
import sys
import unittest

ROOT = Path(__file__).resolve().parents[1]
FILES = [ROOT / 'crates/agent-service/openapi' / name for name in
         ['hagency-v1.openapi.json', 'appservice-v1.openapi.json']]
METHODS = {'get', 'put', 'post', 'delete', 'patch', 'options', 'head', 'trace'}


def require(condition, message):
    if not condition:
        raise ValueError(message)


def camel(name):
    return re.sub('_([a-z])', lambda m: m[1].upper(), name)


def resolve(doc, reference):
    require(reference.startswith('#/'), 'external reference is unsupported: ' + reference)
    value = doc
    for segment in reference[2:].split('/'):
        value = value[segment.replace('~1', '/').replace('~0', '~')]
    return value


def check_example(doc, schema, value):
    if '$ref' in schema:
        return check_example(doc, resolve(doc, schema['$ref']), value)
    if 'anyOf' in schema or 'oneOf' in schema:
        alternatives = schema.get('anyOf', schema.get('oneOf'))
        successes = 0
        for alternative in alternatives:
            try:
                check_example(doc, alternative, value)
                successes += 1
            except (ValueError, KeyError, TypeError):
                pass
        require(successes == 1 if 'oneOf' in schema else successes >= 1, 'example union mismatch')
        return
    if 'const' in schema:
        require(type(value) is type(schema['const']) and value == schema['const'], 'example const mismatch')
    if 'enum' in schema:
        require(value in schema['enum'], 'example enum mismatch')
    types = schema.get('type', [])
    types = [types] if isinstance(types, str) else types
    actual = ('null' if value is None else 'boolean' if isinstance(value, bool) else
              'integer' if isinstance(value, int) else 'number' if isinstance(value, float) else
              'string' if isinstance(value, str) else 'array' if isinstance(value, list) else
              'object' if isinstance(value, dict) else 'unknown')
    require(not types or actual in types or actual == 'integer' and 'number' in types, 'example type mismatch')
    if actual == 'object':
        require(all(k in value for k in schema.get('required', [])), 'example missing required field')
        properties = schema.get('properties', {})
        require(schema.get('additionalProperties') is not False or set(value) <= set(properties), 'example unknown field')
        for key, item in value.items():
            if key in properties:
                check_example(doc, properties[key], item)
    if actual == 'array':
        require('maxItems' not in schema or len(value) <= schema['maxItems'], 'example array too long')
        require(not schema.get('uniqueItems') or len({json.dumps(v, sort_keys=True) for v in value}) == len(value), 'example nonunique items')
        for item in value:
            check_example(doc, schema.get('items', {}), item)
    if actual in ['integer', 'number']:
        require('minimum' not in schema or value >= schema['minimum'], 'example below minimum')
        require('maximum' not in schema or value <= schema['maximum'], 'example above maximum')
    if actual == 'string':
        require('maxLength' not in schema or len(value) <= schema['maxLength'], 'example string too long')
        require('pattern' not in schema or re.search(schema['pattern'], value) is not None, 'example pattern mismatch')


def request_schema_names(doc):
    """Find schemas consumed by request bodies, including nested references."""
    names, visited = set(), set()
    def visit(value):
        if isinstance(value, dict):
            reference = value.get('$ref')
            if reference and reference not in visited:
                visited.add(reference)
                if reference.startswith('#/components/schemas/'):
                    names.add(reference.rsplit('/', 1)[1])
                visit(resolve(doc, reference))
            for item in value.values():
                visit(item)
        elif isinstance(value, list):
            for item in value:
                visit(item)
    for item in doc['paths'].values():
        for operation in item.values():
            if isinstance(operation, dict) and 'requestBody' in operation:
                visit(operation['requestBody'])
    return names


def check_rust_schema(schema, metadata, is_input=False):
    source = (ROOT / metadata['file']).read_text()
    name = metadata['name']
    matches = list(re.finditer(r'(?:pub )?struct ' + re.escape(name) + r'\s*\{(.*?)\n\s*\}', source, re.S))
    if metadata.get('enum'):
        require('enum ' + name in source, 'missing enum ' + name)
        require('tag = "mode", rename_all = "snake_case", deny_unknown_fields' in source, 'Room policy tag/strictness drift')
        require(set(v['properties']['mode']['const'] for v in schema['oneOf']) == {'inherit_project', 'allow_list', 'disabled'}, 'Room policy variants drift')
        block = re.search(r'pub enum RoomCreationPolicy\s*\{(.*?)\n\}', source, re.S)[1]
        expected = {'InheritProject': {'deny'}, 'AllowList': {'allow', 'deny'}}
        for variant, fields in expected.items():
            body = re.search(variant + r'\s*\{([^}]+)\}', block)[1]
            parsed = dict(re.findall(r'(\w+): ([^,\n]+)', body))
            require(set(parsed) == fields and all(t == 'BTreeSet<String>' for t in parsed.values()), 'Room policy variant field/type drift')
            mode = {'InheritProject': 'inherit_project', 'AllowList': 'allow_list'}[variant]
            documented = next(s for s in schema['oneOf'] if s['properties']['mode']['const'] == mode)
            require(set(documented['properties']) == fields | {'mode'} and documented.get('additionalProperties') is False, 'Room policy variant schema drift')
        return
    require(len(matches) > metadata.get('occurrence', 0), 'missing Rust DTO ' + name)
    match = matches[metadata.get('occurrence', 0)]
    fields = []
    defaulted = set()
    for item in re.finditer(r'((?:\s*#\[[^\n]+\]\s*)*)(?:pub )?(\w+): ([^,\n]+),', match[1]):
        attrs, field, typ = item.groups()
        if not re.search(r'\bskip_serializing\b', attrs):
            fields.append((field, typ.strip()))
            if re.search(r'\bdefault\b|\bskip_serializing_if\b', attrs):
                defaulted.add(camel(field))
            # Serde accepts an absent Option even without #[serde(default)].
            # This is independent of nullability. Output-only fields can still
            # be required while carrying null, so use request reachability.
            if is_input and typ.strip().startswith('Option<') and 'deserialize_with' not in attrs:
                defaulted.add(camel(field))
    require([f for f, _ in fields] == metadata['serializedFields'], 'Rust field drift ' + name)
    require(set(schema['properties']) == {camel(f) for f, _ in fields}, 'spec property drift ' + name)
    require(set(schema['required']) == set(schema['properties']) - defaulted, 'Rust required/defaulted field drift: ' + name)
    if metadata.get('strictInput'):
        preceding = source[max(0, match.start() - 300):match.start()]
        require('deny_unknown_fields' in preceding.rsplit('#[derive', 1)[-1], 'Rust strictness drift ' + name)
        require(schema.get('additionalProperties') is False, 'spec strictness missing ' + name)
    for field, typ in fields:
        prop = schema['properties'][camel(field)]
        optional = typ.startswith('Option<')
        require(('anyOf' in prop) == optional, 'Rust nullable drift ' + name + '.' + field)
        if optional:
            require({'type': 'null'} in prop['anyOf'], 'missing explicit null type')
            typ = typ[7:-1]
            prop = next(s for s in prop['anyOf'] if s != {'type': 'null'})
        typ = typ.split('::')[-1]
        if typ.startswith('Vec<') and typ.endswith('>'):
            require(prop.get('type') == 'array' and prop.get('items', {}).get('$ref') == '#/components/schemas/' + typ[4:-1], 'Rust array type drift ' + name + '.' + field)
            continue
        expected = {'String': 'string', 'i64': 'integer', 'usize': 'integer', 'u64': 'integer', 'bool': 'boolean', 'BTreeSet<String>': 'array'}.get(typ)
        require(prop.get('type') == expected if expected else prop.get('$ref') == '#/components/schemas/' + typ, 'Rust type drift ' + name + '.' + field)


def validate(doc):
    require(doc['openapi'] == '3.1.0' and doc['info']['version'] == '1.0.0', 'version drift')
    def walk(value):
        if isinstance(value, dict):
            if '$ref' in value:
                resolve(doc, value['$ref'])
            for key, item in value.items():
                if key == 'examples' and isinstance(item, list):
                    for example in item:
                        check_example(doc, value, example)
                else:
                    walk(item)
        elif isinstance(value, list):
            for item in value:
                walk(item)
    walk(doc)
    for path, expected in doc['x-source-sha256'].items():
        require(hashlib.sha256((ROOT / path).read_bytes()).hexdigest() == expected, 'router source drift, re-review routes: ' + path)
    names = set()
    operations = set()
    for path, item in doc['paths'].items():
        require(path.startswith('/'), 'path must be absolute')
        for method, operation in item.items():
            require(method in METHODS, 'invalid method')
            require(operation['operationId'] not in names, 'duplicate operationId')
            names.add(operation['operationId']); operations.add((path, method))
            require(set(re.findall(r'{(\w+)}', path)) == {p['name'] for p in operation['parameters'] if p['in'] == 'path' and p['required']}, 'path parameter drift')
            source = (ROOT / operation['x-source']['file']).read_text()
            for anchor in operation['x-source']['anchors']:
                require(' '.join(anchor.split()) in ' '.join(source.split()), 'route/source anchor missing: ' + path + ' ' + anchor)
            anchors = ' '.join(operation['x-source']['anchors'])
            documented_guards = re.findall(r'Method::(GET|POST|PUT|DELETE|PATCH|HEAD|OPTIONS)', anchors)
            require(not documented_guards or method.upper() in documented_guards, 'method disagrees with source guard: ' + path)
            require('responses' in operation and operation['responses'], 'no responses')
            for security in operation['security']:
                require(set(security) <= set(doc['components']['securitySchemes']), 'security scheme missing')
            if path.startswith('/hagency/agent-crypto/'):
                require(operation['security'] == [{'deviceBearer': []}], 'Agent crypto device security drift')
            elif path.startswith('/hagency/api/v1/execution/'):
                require(operation['security'] == [{'deviceBearer': []}] and method == 'post', 'execution bearer/method drift')
            elif path == '/hagency/api/v1/devices/current' or '/configuration' in path or path.startswith('/hagency/api/v1/device-configuration/'):
                require(operation['security'] == [{'deviceBearer': []}], 'configuration device security drift')
            elif (path == '/hagency/api/v1/agents' and method == 'post') or (path == '/hagency/api/v1/agents/{agentId}/execution-device' and method == 'put'):
                require(operation['security'] == [{'deviceBearer': []}], 'device management security drift')
            elif path == '/hagency/api/v1/room-project-folder':
                # A hosting daemon asks with its execution device; an owner may use the session.
                require(operation['security'] == [{'deviceBearer': []}, {'userBearer': []}] and method == 'get', 'room project folder bearer/method drift')
            elif path in ('/hagency/api/v1/space-kind', '/hagency/api/v1/federation/space-kind'):
                peer = path.endswith('/federation/space-kind')
                require(method == 'get' and operation['security'] == [{'matrixSignature' if peer else 'matrixBearer': []}], 'project registration authentication drift')
                require({p['name'] for p in operation['parameters'] if p['in'] == 'query' and p['required']} == ({'room','viewer'} if peer else {'room'}), 'project registration query drift')
            elif path.startswith('/hagency/api/v1/') and path not in ['/hagency/api/v1/discovery', '/hagency/api/v1/readiness', '/hagency/api/v1/sessions/pasion']:
                require(operation['security'] == [{'userBearer': []}], 'owner session security drift')
    inputs = request_schema_names(doc)
    for name, schema in doc['components']['schemas'].items():
        if 'x-rust-dto' in schema:
            check_rust_schema(schema, schema['x-rust-dto'], name in inputs)
    if 'userBearer' in doc['components']['securitySchemes']:
        board_types = (ROOT / 'crates/agent-service/src/project_board/types.rs').read_text()
        capability = re.search(r'pub const CAPABILITY: &str = "([^"]+)";', board_types)
        snapshot = doc['components']['schemas']['BoardSnapshot']
        require(capability and snapshot['properties']['capability'].get('const') == capability[1],
                'board snapshot capability differs from Rust')
        api = (ROOT / 'crates/agent-service/src/api.rs').read_text()
        transport = (ROOT / 'crates/agent-service/src/api_transport.rs').read_text()
        api += (ROOT / 'crates/agent-service/src/api_configuration.rs').read_text()
        literal = set((p, m.lower()) for p, m in re.findall(r'path\s*==\s*"(/hagency/api/v1/[^"]+)"\s*&&\s*method\s*==\s*salvo::http::Method::(\w+)', api))
        literal |= {(p, 'post') for p in re.findall(r'"(/hagency/api/v1/execution/[^"]+)" =>', transport)}
        literal |= {(p, 'post') for p in re.findall(r'"(/hagency/api/v1/execution/e2ee-device(?:/revoke)?)" =>', api)}
        literal |= {('/hagency/api/v1/space-kind', 'get'), ('/hagency/api/v1/federation/space-kind', 'get')}
        require(literal <= operations, 'source literal route omitted: ' + str(literal - operations))
        require({p for p, _ in operations if p.startswith('/hagency/api/v1/execution/')} == {p for p, _ in literal if p.startswith('/hagency/api/v1/execution/')}, 'invented transport route')
        require(('/hagency/api/v1/projects', 'post') not in operations, 'unimplemented Space creation advertised')
        require(('/hagency/api/v1/projects/{projectId}/rooms', 'post') not in operations, 'unimplemented Room creation advertised')
        message = doc['paths']['/hagency/api/v1/execution/messages/authorize']['post']
        require(message['requestBody']['content']['application/json']['schema'] == {'$ref': '#/components/schemas/AgentMessage'}, 'message authorization request drift')
        require(message['responses']['200']['content']['application/json']['schema'] == {'type':'object','properties':{'authorization':{'$ref':'#/components/schemas/AgentMessageAuthorization'}},'required':['authorization'],'additionalProperties':False}, 'message authorization response drift')
        discovery = doc['paths']['/hagency/api/v1/agents/discover']['get']
        cursor = {'type':'string','minLength':1,'maxLength':128,'pattern':'^[A-Za-z0-9_-]+$'}
        require(len(discovery['parameters']) == 1 and discovery['parameters'][0]['name'] == 'after' and discovery['parameters'][0]['in'] == 'query' and discovery['parameters'][0]['required'] is False and discovery['parameters'][0]['schema'] == cursor, 'discovery cursor query drift')
        catalog = discovery['responses']['200']['content']['application/json']['schema']
        require(set(catalog['properties']) == {'agents','nextAfter'} and set(catalog['required']) == {'agents','nextAfter'} and catalog['additionalProperties'] is False, 'discovery page response drift')
        require(catalog['properties']['agents'].get('maxItems') == 256 and catalog['properties']['agents']['items'] == {'$ref':'#/components/schemas/DiscoverableAgent'}, 'discovery page bound drift')
        require({key:value for key,value in catalog['properties']['nextAfter'].items() if key != 'description'} == dict(cursor, type=['string','null']), 'discovery next cursor drift')
        for suffix, request in [('prepare', 'FilePrepare'), ('chunk', 'FileChunk'), ('queue', 'FileWrite'), ('status', 'Target')]:
            operation = doc['paths']['/hagency/api/v1/execution/files/' + suffix]['post']
            require(operation['requestBody']['content']['application/json']['schema'] == {'$ref': '#/components/schemas/' + request}, 'file request payload drift: ' + suffix)
            response = operation['responses']['200']['content']['application/json']['schema']
            require(response.get('additionalProperties') is False and response.get('required') == ['delivery'] and response['properties'] == {'delivery': {'$ref': '#/components/schemas/Delivery'}}, 'file response payload drift')
        lookup = doc['paths']['/hagency/api/v1/execution/files/lookup']['post']
        require(lookup['requestBody']['content']['application/json']['schema'] == {'$ref': '#/components/schemas/FileLookup'}, 'file lookup identity drift')
        require(lookup['responses']['200']['content']['application/json']['schema'] == {'type': 'object', 'properties': {'observation': {'$ref': '#/components/schemas/FileObservation'}}, 'required': ['observation'], 'additionalProperties': False}, 'file observation response drift')
        crypto_source = (ROOT / 'crates/agent-service/src/agent_crypto.rs').read_text()
        crypto_prefix = '/hagency/agent-crypto/{agentId}/{generation}'
        crypto_routes = {(crypto_prefix + p, m.lower()) for m, p in re.findall(r'\("(GET|POST)", "(/_matrix/[^"]+)"\) => Ok\(Self::', crypto_source)}
        crypto_routes.add((crypto_prefix + '/provision', 'post'))
        require(len(crypto_routes) == 7, 'identity-only crypto route drift')
        receive_routes = {(crypto_prefix + '/receive' + p[len(crypto_prefix):], m) for p,m in crypto_routes if not p.endswith('/provision')}
        receive_routes |= {(crypto_prefix + '/receive', 'post'), (crypto_prefix + '/receive/_matrix/client/v3/sync', 'get'), (crypto_prefix + '/receive/_matrix/client/v3/keys/claim', 'post')}
        require(len(receive_routes) == 9 and crypto_routes | receive_routes == {(p,m) for p,m in operations if p.startswith('/hagency/agent-crypto/')}, 'Agent crypto route drift')
        sync = doc['paths'][crypto_prefix + '/receive/_matrix/client/v3/sync']['get']
        require({p['name'] for p in sync['parameters'] if p['in'] == 'query'} == {'since','timeout','set_presence','full_state','use_state_after'}, 'receiver sync query drift')
        for suffix, request in [('prepare', 'EncryptedPrepare'), ('ack', 'EncryptedReference'), ('admission', 'EncryptedReference')]:
            operation = doc['paths']['/hagency/api/v1/execution/ciphertexts/' + suffix]['post']
            require(operation['requestBody']['content']['application/json']['schema'] == {'$ref': '#/components/schemas/' + request}, 'encrypted admission request drift')
            require(operation['responses']['200']['content']['application/json']['schema'] == {'type':'object','properties':{'admission':{'$ref':'#/components/schemas/EncryptedAdmission'}},'required':['admission'],'additionalProperties':False}, 'encrypted admission response drift')
        action = doc['components']['schemas']['EncryptedAction']
        require(set(action['properties']) == {'lease','dispatchId','executionId','action','requestId','kind','payload'} and action.get('additionalProperties') is False, 'encrypted action must contain metadata and sealed payload only')
        executor_reply = doc['components']['schemas']['EncryptedReply']
        require(set(executor_reply['properties']) == {'dispatchId','executionId','matrixEventId'} and executor_reply.get('additionalProperties') is False, 'executor reply must contain metadata only')
        candidate = doc['components']['schemas']['ExecutorCryptoCandidateInput']
        require(set(candidate['properties']) == {'lease','bindingId','eventId','mentions','threadRoot'} and candidate.get('additionalProperties') is False, 'executor candidate confirmation must contain metadata only')
        worker_health = doc['paths']['/workers-healthz']['get']
        require(worker_health['security'] == [] and set(worker_health['responses']) == {'200', '503'}, 'worker health security/status drift')
        require(set(doc['components']['schemas']['WorkerQueueHealth']['properties']) == {'name', 'running', 'consecutiveFailures', 'lastSuccessAgeMs', 'lastActivityAgeMs', 'error'}, 'worker health must remain aggregate and body-free')
        require(len(operations) == 140, 'reviewed owner route count drift')
    else:
        require(len(operations) == 4, 'reviewed AS route count drift')
    return len(operations)


class GuardTests(unittest.TestCase):
    def setUp(self):
        self.doc = json.loads(FILES[0].read_text())
    def rejection(self, mutate):
        doc = copy.deepcopy(self.doc); mutate(doc)
        with self.assertRaises((ValueError, KeyError, TypeError)):
            validate(doc)
    def test_worker_health_cannot_include_queue_body(self):
        self.rejection(lambda d: d['components']['schemas']['WorkerQueueHealth']['properties'].update(body={'type':'string'}))
    def test_worker_health_preserves_degraded_status(self):
        self.rejection(lambda d: d['paths']['/workers-healthz']['get']['responses'].pop('503'))
    def test_encrypted_action_never_accepts_plaintext_body(self):
        self.rejection(lambda d: d['components']['schemas']['EncryptedAction']['properties'].update(body={'type':'string'}))
    def test_executor_reply_never_accepts_plaintext_body(self):
        self.rejection(lambda d: d['components']['schemas']['EncryptedReply']['properties'].update(body={'type':'string'}))
    def test_missing_executor_device_route(self):
        self.rejection(lambda d: d['paths'].pop('/hagency/api/v1/execution/e2ee-device'))
    def test_executor_confirmation_never_accepts_plaintext_body(self):
        self.rejection(lambda d: d['components']['schemas']['ExecutorCryptoCandidateInput']['properties'].update(body={'type':'string'}))
    def test_missing_encrypted_execution_action(self):
        self.rejection(lambda d: d['paths'].pop('/hagency/api/v1/execution/encrypted/action'))
    def test_missing_owner_key_claim(self):
        self.rejection(lambda d: d['paths'].pop('/hagency/agent-crypto/{agentId}/{generation}/receive/_matrix/client/v3/keys/claim'))
    def test_encrypted_execution_device_boundary(self):
        self.rejection(lambda d: d['paths']['/hagency/api/v1/execution/encrypted/action']['post'].update(security=[{'userBearer': []}]))
    def test_missing_encrypted_ack(self):
        self.rejection(lambda d: d['paths'].pop('/hagency/api/v1/execution/ciphertexts/ack'))
    def test_encrypted_prepare_never_accepts_plaintext(self):
        self.rejection(lambda d: d['components']['schemas']['EncryptedPrepare']['properties'].update(body={'type':'string'}))
    def test_encrypted_ack_requires_device(self):
        self.rejection(lambda d: d['paths']['/hagency/api/v1/execution/ciphertexts/ack']['post'].update(security=[{'userBearer': []}]))
    def test_missing_original_ciphertext_route(self):
        self.rejection(lambda d: d['paths'].pop('/hagency/api/v1/execution/ciphertexts/read'))
    def test_ciphertext_poll_requires_device(self):
        self.rejection(lambda d: d['paths']['/hagency/api/v1/execution/ciphertexts/poll']['post'].update(security=[{'userBearer': []}]))
    def test_ciphertext_read_never_accepts_arbitrary_room_url(self):
        self.rejection(lambda d: d['components']['schemas']['CipherRead']['properties'].update(url={'type':'string'}))
    def test_missing_crypto_receive_sync(self):
        self.rejection(lambda d: d['paths'].pop('/hagency/agent-crypto/{agentId}/{generation}/receive/_matrix/client/v3/sync'))
    def test_receiver_has_no_caller_filter(self):
        self.rejection(lambda d: d['paths']['/hagency/agent-crypto/{agentId}/{generation}/receive/_matrix/client/v3/sync']['get']['parameters'].append({'name':'filter','in':'query','required':False,'schema':{'type':'string'}}))
    def test_missing_real_route(self):
        self.rejection(lambda d: d['paths'].pop('/hagency/api/v1/execution/events/authorize-tool'))
    def test_missing_attachment_route(self):
        self.rejection(lambda d: d['paths'].pop('/hagency/api/v1/execution/files/attachments'))
    def test_attachment_requires_device(self):
        self.rejection(lambda d: d['paths']['/hagency/api/v1/execution/files/attachments']['post'].update(security=[{'userBearer': []}]))
    def test_missing_file_delivery_route(self):
        self.rejection(lambda d: d['paths'].pop('/hagency/api/v1/execution/files/queue'))
    def test_file_status_requires_device(self):
        self.rejection(lambda d: d['paths']['/hagency/api/v1/execution/files/status']['post'].update(security=[{'userBearer': []}]))
    def test_file_lookup_requires_device(self):
        self.rejection(lambda d: d['paths']['/hagency/api/v1/execution/files/lookup']['post'].update(security=[{'userBearer': []}]))
    def test_file_lookup_has_no_write_payload(self):
        self.rejection(lambda d: d['paths']['/hagency/api/v1/execution/files/lookup']['post']['requestBody']['content']['application/json'].update(schema={'$ref': '#/components/schemas/FilePrepare'}))
    def test_file_lookup_closure_is_boolean(self):
        self.rejection(lambda d: d['components']['schemas']['FileObservation']['properties'].update(preparationClosed={'type':'string'}))
    def test_file_payload_drift(self):
        self.rejection(lambda d: d['paths']['/hagency/api/v1/execution/files/queue']['post']['requestBody']['content']['application/json'].update(schema={'$ref': '#/components/schemas/Target'}))
    def test_file_response_private_field(self):
        self.rejection(lambda d: d['components']['schemas']['Delivery']['properties'].update(workerToken={'type': 'string'}))
    def test_board_snapshot_tracks_server_capability(self):
        self.rejection(lambda d: d['components']['schemas']['BoardSnapshot']['properties']['capability'].update(const='obsolete'))
    def test_missing_board_route(self):
        self.rejection(lambda d: d['paths'].pop('/hagency/api/v1/projects/{projectId}/board'))
    def test_wrong_board_bearer(self):
        self.rejection(lambda d: d['paths']['/hagency/api/v1/projects/{projectId}/tasks']['post'].update(security=[{'deviceBearer': []}]))
    def test_wrong_method(self):
        self.rejection(lambda d: d['paths']['/hagency/api/v1/execution/events/ack'].update(get=d['paths']['/hagency/api/v1/execution/events/ack'].pop('post')))
    def test_wrong_bearer(self):
        self.rejection(lambda d: d['paths']['/hagency/api/v1/execution/events/start']['post'].update(security=[{'userBearer': []}]))
    def test_create_requires_current_device(self):
        self.rejection(lambda d: d['paths']['/hagency/api/v1/agents']['post'].update(security=[{'userBearer': []}]))
    def test_assign_requires_current_device(self):
        self.rejection(lambda d: d['paths']['/hagency/api/v1/agents/{agentId}/execution-device']['put'].update(security=[{'userBearer': []}]))
    def test_configuration_requires_current_device(self):
        self.rejection(lambda d: d['paths']['/hagency/api/v1/agents/{agentId}/configuration']['get'].update(security=[{'userBearer': []}]))
    def test_room_project_folder_accepts_execution_device(self):
        self.rejection(lambda d: d['paths']['/hagency/api/v1/room-project-folder']['get'].update(security=[{'userBearer': []}]))
    def test_missing_room_project_folder_route(self):
        self.rejection(lambda d: d['paths'].pop('/hagency/api/v1/room-project-folder'))
    def test_private_or_missing_field(self):
        self.rejection(lambda d: d['components']['schemas']['ReplyIntent']['properties'].update(workerToken={'type': 'string'}))
    def test_discovery_requires_the_bounded_after_query(self):
        self.rejection(lambda d: d['paths']['/hagency/api/v1/agents/discover']['get'].update(parameters=[]))
    def test_discovery_response_keeps_the_next_page_cursor(self):
        self.rejection(lambda d: d['paths']['/hagency/api/v1/agents/discover']['get']['responses']['200']['content']['application/json']['schema']['properties'].pop('nextAfter'))
    def test_optional_input_is_omittable_and_still_nullable(self):
        manifest = self.doc['components']['schemas']['Manifest']
        check_example(self.doc, manifest, {'filename': 'example.txt', 'bytes': 1, 'sha256': 'a' * 64})
        self.assertNotIn('caption', manifest['required'])
        self.assertIn({'type': 'null'}, manifest['properties']['caption']['anyOf'])
    def test_nullable_input_cannot_be_made_required(self):
        self.rejection(lambda d: d['components']['schemas']['Manifest']['required'].append('caption'))
    def test_nullable_output_can_still_be_required(self):
        self.assertIn('ownerDirectRoomId', self.doc['components']['schemas']['Agent']['required'])
        self.rejection(lambda d: d['components']['schemas']['Agent']['required'].remove('ownerDirectRoomId'))
    def test_rust_type_drift(self):
        self.rejection(lambda d: d['components']['schemas']['DeviceGrant']['properties']['generation'].update(type='string', examples=['bad']))
    def test_non_strict_request(self):
        self.rejection(lambda d: d['components']['schemas']['Start'].update(additionalProperties=True))
    def test_unresolved_ref(self):
        self.rejection(lambda d: d['components']['schemas']['Start']['properties'].update(lease={'$ref': '#/components/schemas/Unknown'}))
    def test_bad_example(self):
        self.rejection(lambda d: d['components']['schemas']['Finish'].update(examples=[{'lease': {}, 'dispatchId': 'x', 'executionId': 'e', 'outcome': 'success'}]))


if __name__ == '__main__':
    try:
        if len(sys.argv) == 3 and sys.argv[1] == '--check-get-response':
            doc = json.loads(FILES[0].read_text())
            schema = doc['paths'][sys.argv[2]]['get']['responses']['200']['content']['application/json']['schema']
            check_example(doc, schema, json.load(sys.stdin))
            sys.exit(0)
        for path in FILES:
            count = validate(json.loads(path.read_text()))
            print(f'{path.relative_to(ROOT)}: {count} operations validated')
        if '--self-test' in sys.argv:
            result = unittest.TextTestRunner(stream=sys.stdout, verbosity=0).run(unittest.defaultTestLoader.loadTestsFromTestCase(GuardTests))
            sys.exit(0 if result.wasSuccessful() else 1)
    except (ValueError, KeyError, TypeError) as error:
        print('OpenAPI validation failed:', error, file=sys.stderr)
        sys.exit(1)
