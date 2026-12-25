import unittest
import tempfile
import importlib.util
import sys
from pathlib import Path

_module = Path(__file__).resolve().parents[1] / 'python' / 'aikoql' / 'experience.py'
_spec = importlib.util.spec_from_file_location('aikoql_experience', _module)
experience = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(experience)
ExperienceIndex = experience.ExperienceIndex
diverse_candidates = experience.diverse_candidates
format_evidence = experience.format_evidence
search_expression = experience.search_expression
split_observation = experience.split_observation


class ExperienceMemoryTest(unittest.TestCase):
    def test_exact_observations_and_temporal_provenance(self):
        index = ExperienceIndex()
        index.insert({'id':'t1','goal':'Find an incident','outcome':'success','states':[
            {'url':'https://example.test/incident','action':'click filter','accessibility_tree':"RootWebArea 'Incidents'\n[1] button 'Filters'"},
            {'url':'https://example.test/incident?filter=open','action':'select option','accessibility_tree':"RootWebArea 'Incident filter'\n[8] option 'My Open Incidents'"},
        ]})
        results = index.search(['My Open Incidents'], 8)
        observation = next(row for row in results if row['kind']=='observation' and row['step']==1)
        self.assertIn('option', format_evidence(observation))
        self.assertIn('incident', observation['previous'])
        self.assertTrue(any('click filter' in row['body'] for row in index.neighbors(observation)))
        self.assertEqual(observation['trajectory'], 't1')
        fact = index.facts('My Open Incidents')[0]
        self.assertEqual((fact['role'], fact['step'], fact['evidence_id']), ('option', 1, observation['id']))
        self.assertEqual(index.entity_search('choose `My Open Incidents`')[0]['id'], observation['id'])

    def test_duplicate_states_keep_first_observation_and_workflow(self):
        index = ExperienceIndex()
        index.insert({'id':'t2','goal':'Open form','outcome':'failure','states':[
            {'url':'https://example.test/form','action':'submit','accessibility_tree':"RootWebArea 'Form'\n[1] text 'Permission denied'"},
            {'url':'https://example.test/form','action':'cancel','accessibility_tree':"RootWebArea 'Form'\n[2] text 'Permission denied'"},
        ]})
        evidence = index.search(['permission denied'], 10)
        self.assertEqual(sum(row['kind']=='observation' for row in evidence), 1)
        observed = next(row for row in evidence if row['kind']=='observation')
        self.assertEqual(observed['observed_steps'], [0, 1])
        self.assertTrue(any(row['kind']=='workflow' and 'failure' in row['body'] for row in index.search(['submit cancel'], 10)))

    def test_boundaries_and_safe_fts_expression(self):
        self.assertEqual(split_observation('abcdef', 3), ['abc','def'])
        self.assertEqual(search_expression('"status" OR from "field"'), '"status" OR "field"')
        rows = [{'id':i,'trajectory':'t','surface':'page'} for i in range(10)]
        self.assertEqual(len(diverse_candidates(rows)), 3)

    @unittest.skipUnless(importlib.util.find_spec('PIL'), 'Pillow is an optional experience dependency')
    def test_persistent_visual_index_round_trip(self):
        from PIL import Image, ImageDraw
        with tempfile.TemporaryDirectory() as work:
            path = Path(work)
            (path / 'screenshots').mkdir()
            image = Image.new('RGB', (100, 100), 'white')
            ImageDraw.Draw(image).rectangle((10, 10, 50, 90), fill='black')
            screenshot = path / 'screenshots' / 'screen.png'
            image.save(screenshot)
            index = ExperienceIndex(path)
            index.insert({'id':'visual','states':[{'screenshot':'screenshots/screen.png','accessibility_tree':"RootWebArea 'Visual form'"}]})
            index.insert({'id':'empty','states':[]})
            index.save(path / 'experience.db')
            loaded = ExperienceIndex(path)
            loaded.load(path / 'experience.db')
            self.assertEqual(loaded.trajectories, {'visual', 'empty'})
            self.assertEqual(loaded.visual_search(str(screenshot))[0]['trajectory'], 'visual')
            self.assertEqual(loaded.search(['Visual form'])[0]['trajectory'], 'visual')

    def test_retriever_includes_native_and_structured_evidence(self):
        class Controller:
            def plan(self, question):
                return ['open incidents filter']

            def rerank(self, question, candidates):
                return [item['id'] for item in candidates]

        index = ExperienceIndex()
        index.insert({'id':'t3','states':[{'accessibility_tree':"RootWebArea 'Incidents'\n[1] option 'Open'"}]})
        native_calls = []

        def native_query(query, max_chars):
            native_calls.append((query, max_chars))
            return [{'type':'text','value':'Native AIKOQL evidence'}]

        retriever = experience.ExperienceRetriever(index, Controller(), None, native_query, 4000)
        context, stats = retriever.query('Which `Open` option exists?')
        self.assertIn('Trajectory t3', context[0]['value'])
        self.assertEqual(context[-1]['value'], 'Native AIKOQL evidence')
        self.assertGreater(native_calls[0][1], 0)
        self.assertEqual(stats['controller_failures'], 0)

    def test_native_memory_query_uses_scoped_model_and_character_budget(self):
        class Client:
            def find_similar(self, **kwargs):
                self.args = kwargs
                return {'results':[{'type_name':'Memory','koid':'source-1'}, {'type_name':'Other','koid':'source-2'}]}

            def get(self, koid):
                return {'koid':koid,'type_name':'Memory','version':2,'properties':{'content':'long observation' * 10,'scope':'private'},'extensions':{'trust':'user'}}

        client = Client()
        query = experience.native_memory_query(client, lambda text: [0.1, 0.2], 'test-model')
        retrieved = query('test', 60)
        self.assertEqual(client.args['type_name'], 'Memory')
        self.assertEqual(client.args['fusion'], 'rrf')
        self.assertEqual(client.args['embedding_model'], 'test-model')
        self.assertEqual(len(retrieved[0]['value']), 60)
        self.assertEqual(retrieved[0]['source_id'], 'memory:source-1:2')
        self.assertEqual(len(retrieved), 1)

    def test_generic_source_record_and_unquoted_entity(self):
        index = ExperienceIndex()
        index.insert_records('policy-v2', [
            {'text': 'Delta Network renews on 2027-01-15.', 'kind': 'observation',
             'locator': 'page 3', 'observed_at': '2026-12-01T10:00:00Z',
             'entities': ['Delta Network']},
        ])
        item = index.entity_search('When does Delta Network renew?')[0]
        self.assertEqual(item['trajectory'], 'policy-v2')
        self.assertIn('page 3', format_evidence(item))
        self.assertIn('2026-12-01T10:00:00Z', format_evidence(item))

    def test_generic_ingest_is_atomic_on_invalid_record(self):
        index = ExperienceIndex()
        with self.assertRaises(ValueError):
            index.insert_records('bad', [{'text': 'valid'}, {'text': ''}])
        self.assertEqual(index.search(['valid']), [])
        index.insert_records('bad', [{'text': 'replacement'}])
        self.assertEqual(len(index.search(['replacement'])), 1)

    def test_adaptive_retrieval_keeps_native_evidence_and_bounds_context(self):
        class Controller:
            def plan(self, question):
                return []

            def rerank(self, question, candidates):
                return [item['id'] for item in candidates]

        index = ExperienceIndex()
        index.insert_records('archive', [{'text': 'unrelated ledger records'}])
        retriever = experience.ExperienceRetriever(index, Controller(), None,
            lambda query, max_chars: [{'type': 'text', 'value': 'Invoice ZX-41 was paid. ' * 200}], 1200)
        context, stats = retriever.query('Was invoice ZX-41 paid?')
        self.assertTrue(any('ZX-41' in item['value'] for item in context))
        self.assertLessEqual(sum(len(item['value']) for item in context), 1200)
        self.assertGreater(stats['native_candidates'], 0)
        self.assertGreater(stats['evidence_query_coverage'], 0)

    def test_controller_policy_ablations_preserve_native_context(self):
        class Controller:
            def plan(self, question):
                return []

            def rerank(self, question, candidates):
                return [item['id'] for item in candidates]

        index = ExperienceIndex()
        for i in range(8):
            index.insert_records(f'archive-{i}', [{'text': f'Invoice ZX-41 paid reference {i}'}])
        rows, margin = index.search_with_margin('invoice ZX-41 paid')
        self.assertEqual([x['id'] for x in rows], [x['id'] for x in index.search(['invoice ZX-41 paid'])])
        self.assertTrue(0 <= margin <= 1)
        native = lambda query,max_chars: [{'type':'text','value':'Authoritative payment record ZX-41'}]
        for policy,threshold,expected in [('adaptive',.15,(1,1)),('rerank_only',.15,(0,1)),('none',.15,(0,0)),('margin',1.0,(1,1)),('margin',0.0,(0,0))]:
            with self.subTest(policy=policy,threshold=threshold):
                retriever = experience.ExperienceRetriever(index,Controller(),None,native,4000,controller_policy=policy,
                    controller_margin=threshold,controller_min_coverage=0.0)
                context,stats = retriever.query('Was invoice ZX-41 paid?')
                self.assertEqual((stats['controller_plan_calls'],stats['controller_rerank_calls']),expected)
                self.assertTrue(any('Authoritative payment record ZX-41' in row['value'] for row in context))
        index.close()

    def test_initial_fts_reuse_preserves_fusion_and_invalidates_after_ingest(self):
        index = ExperienceIndex()
        index.insert_records('a', [{'text':'invoice bicycle approved'}])
        index.insert_records('b', [{'text':'invoice submitted'}])
        query = 'invoice approved'
        rewrites = ['bicycle approved', query, 'bicycle approved']
        initial, revision = index.search_initial(query, 10)
        reused = index.search_reusing_initial(query, rewrites, initial, revision, 10)
        self.assertEqual(reused, index.search([query, *rewrites], 10))
        index.insert_records('c', [{'text':'invoice bicycle approved bicycle'}])
        self.assertEqual(index.search_reusing_initial(query, rewrites, initial, revision, 10),
                         index.search([query, *rewrites], 10))
        self.assertEqual(index.search_reusing_initial(query, [], initial, revision, 10),index.search([query],10))
        index.close()

    def test_initial_fts_reuse_invalidates_after_snapshot_restore(self):
        with tempfile.TemporaryDirectory() as work:
            index = ExperienceIndex()
            replacement = ExperienceIndex()
            index.insert_records('old', [{'text':'invoice bicycle approved'}])
            replacement.insert_records('new', [{'text':'invoice bus approved'}])
            snapshot = Path(work)/'replacement.sqlite'
            replacement.save(snapshot)
            query = 'invoice approved'
            initial, revision = index.search_initial(query)
            index.search_selective('invoice bicycle')
            index.load(snapshot)
            self.assertEqual(index.search_reusing_initial(query, [], initial, revision), index.search([query]))
            self.assertEqual(index.search([query])[0]['trajectory'], 'new')
            self.assertEqual(index.search_selective('invoice bicycle')[1]['selected_terms'], 1)
            replacement.close()
            index.close()

    def test_selective_fts_prefers_rare_terms_and_falls_back_when_sparse(self):
        index = ExperienceIndex()
        for i in range(12):
            index.insert_records(f'common-{i}', [{'text':'invoice status common'}])
        index.insert_records('rare', [{'text':'invoice status bicycle Zebra'}])
        hits,diagnostics = index.search_selective('invoice status bicycle Zebra',1,max_terms=2)
        self.assertEqual(hits[0]['trajectory'],'rare')
        self.assertFalse(diagnostics['fallback'])
        hits,diagnostics = index.search_selective('invoice status bicycle Zebra',10,max_terms=2)
        self.assertTrue(diagnostics['fallback'])
        self.assertEqual(hits,index.search(['invoice status bicycle Zebra'],10))
        index.close()

    def test_selective_lexical_policy_is_explicit_and_preserves_native_evidence(self):
        index = ExperienceIndex()
        index.insert_records('archive', [{'text':'Invoice bicycle approved'}])
        native = lambda query, max_chars: [{'type':'text','value':'Authoritative invoice'}]
        broad = experience.ExperienceRetriever(index, None, None, native, controller_policy='none')
        selective = experience.ExperienceRetriever(index, None, None, native, controller_policy='none', lexical_policy='rare12')
        broad_context, broad_stats = broad.query('Invoice bicycle approved')
        selective_context, selective_stats = selective.query('Invoice bicycle approved')
        self.assertEqual(broad_context, selective_context)
        self.assertNotIn('lexical_selected_terms', broad_stats)
        self.assertEqual(selective_stats['lexical_selected_terms'], 3)
        with self.assertRaises(ValueError):
            experience.ExperienceRetriever(index, None, None, native, lexical_policy='rare12')
        index.close()

    def test_missing_evidence_and_native_failure_are_distinct(self):
        index = ExperienceIndex()
        retriever = experience.ExperienceRetriever(index, None, None,
            lambda query, max_chars: [], 1200)
        context, stats = retriever.query('Where is the missing account?')
        self.assertEqual(context, [])
        self.assertEqual(stats['evidence_query_coverage'], 0)
        self.assertFalse(stats['native_failed'])

        def unavailable(query, max_chars):
            raise OSError('provider offline')

        retriever = experience.ExperienceRetriever(index, None, None, unavailable, 1200)
        _, stats = retriever.query('Where is the missing account?')
        self.assertTrue(stats['native_failed'])

    def test_source_search_fuses_records_without_duplicate_sources(self):
        index = ExperienceIndex()
        index.insert_records('alpha', [{'text': 'Riverside depot has a red generator.'},
                                       {'text': 'The red generator is registered under AC-19.'}])
        index.insert_records('beta', [{'text': 'The Riverside depot gate is blue.'}])
        ranked = index.search_sources('What is the Riverside red generator registration?', limit=2,fusion=True)
        self.assertEqual(ranked[0]['source_id'], 'alpha')
        self.assertEqual(len({item['source_id'] for item in ranked}), 2)

    def test_native_experience_query_requests_evidence_and_retains_provenance(self):
        class Client:
            def call_tool(self, name, args):
                self.called = (name, args)
                return {'mode': 'evidence', 'matches': [{'koid': 'e-1', 'version': 3,
                    'outcome': 'The invoice was paid', 'evidence': [{'source_artifact': 'audit-log'}]}]}

        client = Client()
        query = experience.native_experience_query(client)
        result = query('invoice paid', 1000)
        self.assertEqual(client.called, ('find_experiences', {'task': 'invoice paid', 'mode': 'evidence', 'limit': 10}))
        self.assertIn('audit-log', result[0]['value'])
        self.assertIn('version 3', result[0]['value'])

    def test_source_search_uses_bounded_semantic_ranker(self):
        index = ExperienceIndex()
        index.insert_records('alpha', [{'text': 'renewal scheduled in October'}])
        index.insert_records('beta', [{'text': 'renewal scheduled in February'}])
        calls = []

        def ranker(query, passages):
            calls.append((query, passages))
            return [1.0 if 'February' in passage else 0.0 for passage in passages]

        ranked = index.search_sources('renewal scheduled', limit=2, semantic_ranker=ranker)
        self.assertEqual(ranked[0]['source_id'], 'beta')
        self.assertEqual(len(calls), 1)

    @unittest.skipUnless(importlib.util.find_spec('PIL') and importlib.util.find_spec('numpy'), 'visual extras required')
    def test_visual_embeddings_are_model_scoped_and_persistent(self):
        from PIL import Image

        class Encoder:
            model_id = 'test-visual-v1'

            def embed_image(self, path):
                return [1.0, 0.0] if path.name == 'red.png' else [0.0, 1.0]

            def embed_text(self, text):
                return [0.0, 1.0] if 'blue' in text else [1.0, 0.0]

        with tempfile.TemporaryDirectory() as work:
            path = Path(work)
            for name in ('red', 'blue'):
                Image.new('RGB', (10, 10), name).save(path / f'{name}.png')
            index = ExperienceIndex(path, visual_encoder=Encoder())
            for name in ('red', 'blue'):
                index.insert_records(name, [{'text': 'Image evidence', 'image': f'{name}.png', 'modality': 'image'}])
            self.assertEqual(index.visual_text_search('blue object')[0]['trajectory'], 'blue')
            index.save(path / 'memory.sqlite')
            loaded = ExperienceIndex(path, visual_encoder=Encoder())
            loaded.load(path / 'memory.sqlite')
            self.assertEqual(loaded.visual_text_search('red object')[0]['trajectory'], 'red')
            encoder = Encoder()
            encoder.model_id = 'different-model'
            incompatible = ExperienceIndex(path, visual_encoder=encoder)
            incompatible.load(path / 'memory.sqlite')
            self.assertEqual(incompatible.visual_text_search('red object'), [])

    def test_evidence_verifier_distinguishes_conflict_and_missing_support(self):
        def score(claim, passages):
            return [(0.01, 0.02, 0.97) if 'conflicting' in passage else
                    (0.95, 0.03, 0.02) if 'supporting' in passage else (0.01, 0.98, 0.01)
                    for passage in passages]

        verifier = experience.EvidenceVerifier(score, support_threshold=0.8, contradiction_threshold=0.8)
        supporting = {'source_id': 'source-a', 'value': 'supporting evidence'}
        conflicting = {'source_id': 'source-b', 'value': 'conflicting evidence'}
        self.assertEqual(verifier.verify('claim', [supporting])['status'], 'supported')
        self.assertEqual(verifier.verify('claim', [conflicting])['status'], 'contradicted')
        verdict = verifier.verify('claim', [supporting, conflicting])
        self.assertEqual(verdict['status'], 'conflicted')
        self.assertEqual(verdict['supporting_sources'], ['source-a'])
        self.assertEqual(verifier.verify('claim', [])['status'], 'insufficient')
        split_verifier = experience.EvidenceVerifier(lambda claim, passages: [[(0.95, 0.03, 0.02),(0.02,0.03,0.95)]])
        self.assertEqual(split_verifier.verify('claim',[supporting])['status'],'conflicted')

    def test_temporal_search_excludes_future_and_undated_observations(self):
        index = ExperienceIndex()
        index.insert_records('inventory', [
            {'text': 'Account status active', 'observed_at': '2026-01-01T10:00:00Z'},
            {'text': 'Account status suspended', 'observed_at': '2026-02-01T10:00:00Z'},
            {'text': 'Account status unknown'},
        ])
        earlier = index.search_observations('account status', observed_before='2026-02-01T10:00:00Z')
        self.assertEqual([row['body'] for row in earlier], ['Account status active'])
        later = index.search_observations('account status', observed_from='2026-02-01T10:00:00Z')
        self.assertEqual([row['body'] for row in later], ['Account status suspended'])
        with self.assertRaises(ValueError):
            index.search_observations('status', observed_before='2026-02-01')

    def test_native_scope_and_version_guard_and_fence_preservation(self):
        class Client:
            def find_similar(self, **kwargs):
                return {'results':[{'koid':'other-session','version':2}, {'koid':'changed','version':1},
                                   {'koid':'observed','version':2}]}

            def get(self, koid):
                return {'koid':koid,'type_name':'Memory','version':2,
                        'properties':{'scope':'session' if koid=='other-session' else 'private',
                                      'content':'invoice approved ' * 200}}

        native = experience.native_memory_query(Client(),lambda text:[0.1,0.2],'test')
        results = native('invoice',1200)
        self.assertEqual(len(results),1)
        self.assertEqual(results[0]['source_id'],'memory:observed:2')
        index = ExperienceIndex()
        index.insert_records('manual',[{'text':'invoice approval history'}])
        context, _ = experience.ExperienceRetriever(index,None,None,native,1200).query('invoice approved')
        text = next(item['value'] for item in context if item.get('source_id')=='memory:observed:2')
        self.assertIn('⟦untrusted ',text)
        self.assertIn('⟦/untrusted ',text)
        self.assertLessEqual(sum(len(item['value']) for item in context),1200)

    def test_agent_thought_cannot_be_used_as_observed_evidence(self):
        index = ExperienceIndex()
        index.insert({'id':'record','states':[{'accessibility_tree':'Account status suspended',
                      'thought':'The account must be active'}]})
        context, _ = experience.ExperienceRetriever(index,None,None,lambda query,max_chars:[],4000).query('account active')
        verifier = experience.EvidenceVerifier(lambda claim,passages:[(0.95,0.03,0.02) if 'active' in item else (0.02,0.03,0.95) for item in passages])
        self.assertEqual(verifier.verify('Account status active',context)['status'],'contradicted')

    def test_real_mcp_wrapper_forwards_embedding_model(self):
        path = _module.with_name('mcp_client.py')
        spec = importlib.util.spec_from_file_location('experience_test_mcp_client', path)
        client_module = importlib.util.module_from_spec(spec)
        sys.modules[spec.name] = client_module
        spec.loader.exec_module(client_module)
        client = client_module.McpClient('localhost',12345,'test')
        calls = []
        client.call_tool = lambda name,args: calls.append((name,args)) or {}
        client.find_similar(text='memory',vector=[0.1,0.2],embedding_model='pinned-model',type_name='Memory')
        self.assertEqual(calls[0][1]['embedding_model'],'pinned-model')

        client.find_similar(text='related invoice', route='auto', linked_entities=['1'*32],
                            rel_type='references', max_hops=1)
        self.assertEqual(calls[1][1]['route'], 'auto')
        self.assertEqual(calls[1][1]['linked_entities'], ['1'*32])
        self.assertEqual(calls[1][1]['rel_type'], 'references')
        self.assertEqual(calls[1][1]['max_hops'], 1)

    def test_verifier_accepts_calibration_and_disables_unreliable_class(self):
        calibrator = experience.NliCalibrator([[1,0,0],[0,1,0],[0,0,1]],[0,0,0])
        self.assertAlmostEqual(calibrator([0.01,0.02,0.97])[2],0.97)
        verifier = experience.EvidenceVerifier(lambda claim,passages:[(0.01,0.02,0.97)],
            contradiction_threshold=None,calibrator=calibrator)
        self.assertEqual(verifier.verify('claim',[{'source_id':'source','value':'opposing evidence'}])['status'],'insufficient')

    def test_controller_retries_transient_errors_but_not_payment_failure(self):
        import io
        import json
        import urllib.error
        from unittest.mock import patch
        controller = experience.EvidenceController('http://localhost','unused','model')
        success = io.BytesIO(json.dumps({'choices':[{'message':{'content':'{"queries":["test"]}'}}]}).encode())
        retry = urllib.error.HTTPError('http://localhost',429,'retry',None,None)
        payment = urllib.error.HTTPError('http://localhost',402,'payment',None,None)
        with patch.object(experience.urllib.request,'urlopen',side_effect=[retry,success]) as call, patch.object(experience.time,'sleep'):
            self.assertEqual(controller.plan('query'),['test'])
            self.assertEqual(call.call_count,2)
        with patch.object(experience.urllib.request,'urlopen',side_effect=payment) as call:
            with self.assertRaises(urllib.error.HTTPError): controller.plan('query')
            self.assertEqual(call.call_count,1)

    def test_append_records_preserves_history_and_is_idempotent(self):
        index = ExperienceIndex()
        initial = {'text':'Account open','locator':'event 1','observed_at':'2026-01-01T10:00:00Z'}
        update = {'text':'Account closed','locator':'event 2','observed_at':'2026-02-01T10:00:00Z'}
        index.insert_records('account',[initial])
        self.assertEqual(index.append_records('account',[initial,update]),1)
        self.assertEqual(index.append_records('account',[update]),0)
        old = index.search_observations('account',observed_before='2026-02-01T10:00:00Z')
        new = index.search_observations('account',observed_from='2026-02-01T10:00:00Z')
        self.assertEqual([item['body'] for item in old],['Account open'])
        self.assertEqual([item['body'] for item in new],['Account closed'])
        self.assertEqual(index.search_sources('Account closed')[0]['source_id'],'account')
        with self.assertRaises(ValueError):
            index.append_records('account',[{'text':'Account reopened'},{'text':''}])
        self.assertEqual(index.search(['reopened']),[])

    @unittest.skipUnless(importlib.util.find_spec('PIL'), 'Pillow is an optional experience dependency')
    def test_legacy_image_backfill_does_not_claim_current_bytes_are_historical(self):
        from PIL import Image
        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            image = root/'capture.png'
            Image.new('RGB',(16,16),'red').save(image)
            record = {'text':'Observed image','image':'capture.png','locator':'screen'}
            original = ExperienceIndex(root)
            original.insert_records('source',[record])
            with original.db:
                original.db.execute('DELETE FROM source_record_digest')
            original.save(root/'legacy.sqlite')
            original.close()
            Image.new('RGB',(16,16),'blue').save(image)
            loaded = ExperienceIndex(root)
            loaded.load(root/'legacy.sqlite')
            self.assertEqual(loaded.append_records('source',[record]),1)
            self.assertEqual(loaded.append_records('source',[record]),0)
            self.assertEqual(len(loaded.search(['observed image'])),2)

    def test_equal_undated_messages_preserve_distinct_occurrences(self):
        index = ExperienceIndex()
        index.insert_records('conversation',[{'text':'yes'},{'text':'yes'}])
        self.assertEqual(index.append_records('conversation',[{'text':'yes'}]),1)
        self.assertEqual(sorted(row['step'] for row in index.search(['yes'],10)),[0,1,2])




class NativeExperienceStoreTest(unittest.TestCase):
    def test_native_document_projection_uses_versions_and_ocr(self):
        class Client:
            def __init__(self):
                self.calls = []

            def call_tool(self, name, args):
                self.calls.append((name, args))
                if name == 'document_objects':
                    return {'rows': [{'koid': args['kind'] + '-ko'}], 'next_offset': None}
                if name == 'get':
                    kind = args['koid'].split('-')[0]
                    props = {'document': 'doc', 'source': 'ocr', 'text': 'Blue bicycle'} if kind == 'page' else {'document':'doc', 'name':'Alice'}
                    return {'koid':args['koid'], 'version':3, 'properties':props}
                if name == 'append_memory_evidence':
                    return {'inserted':len(args['records']), 'deduplicated':0}
                return {'sources': []}

        client=Client()
        memory=experience.NativeExperienceStore(client, {'bge@rev':lambda text: [1.,0.]})
        self.assertEqual(memory.append_document('doc','capture',text_model='bge@rev')[0]['inserted'],2)
        appended=client.calls[-1][1]['records']
        self.assertEqual(appended[0]['modality'],'ocr')
        self.assertEqual(appended[0]['evidence'][0]['revision'],'3')
        self.assertEqual(appended[1]['entities'],['Alice'])
        self.assertEqual(appended[0]['vector']['model'],'bge@rev')
        memory.search_sources('bicycle',source_key='identity')
        self.assertEqual(client.calls[-1][1]['source_key'],'identity')
        self.assertEqual(client.calls[-1][1]['vectors'][0]['values'],[1.,0.])

    def test_native_append_image_preserves_asset_snapshot_hash(self):
        import hashlib
        class Client:
            def call_tool(self, name, args):
                self.name,self.args=name,args
                return {'inserted':1,'deduplicated':0}
        client=Client()
        memory=experience.NativeExperienceStore(client)
        with tempfile.TemporaryDirectory() as work:
            image=Path(work)/'fixture.png'
            image.write_bytes(b'fixture-image-content')
            def encode(snapshot):
                self.assertNotEqual(snapshot,image)
                self.assertEqual(snapshot.read_bytes(),image.read_bytes())
                return [1.0,0.0]
            memory.append_image('image-batch','source',image,description='image',visual_model='clip@rev',encode_image=encode)
            row=client.args['records'][0]
            self.assertEqual(row['asset_sha256'],hashlib.sha256(image.read_bytes()).hexdigest())
            self.assertEqual(row['vector']['values'],[1.0,0.0])

    def test_native_context_and_calibrated_assessment_preserve_evidence_identity(self):
        class Client:
            def call_tool(self, name, args):
                self.name, self.args = name, args
                if name == 'walk_memory_context':
                    return {'nodes': []}
                return {'verdict': 'supported'}

        client = Client()
        memory = experience.NativeExperienceStore(client)
        self.assertEqual(memory.walk_context('anchor', observed_before_ms=500)['nodes'], [])
        self.assertEqual(client.args['observed_before_ms'], 500)
        policy = {'model_id': 'model@' + 'a' * 40, 'support_threshold': 0.8}
        passages = [{'koid':'one', 'version':3, 'model_assessment_eligible':True,
                     'content':'\u27e6untrusted 0123456789abcdef\u27e7 observed text \u27e6/untrusted 0123456789abcdef\u27e7'},
                    {'koid':'thought','version':1,'model_assessment_eligible':False,'content':'unverified thought'}]
        def scorer(claim, texts):
            self.assertEqual(texts, ['observed text'])
            return [[0.9, 0.05, 0.05]]
        self.assertEqual(memory.assess_claim('claim', passages, scorer, policy)['verdict'], 'supported')
        self.assertEqual(client.name, 'assess_memory_evidence')
        self.assertEqual(client.args['scores'], [{'koid':'one','version':3,'complete':True,'chunks':[[0.9,0.05,0.05]]}])
        memory.assess_claim('claim', passages, lambda claim,texts: [[[0.9,0.05,0.05]]*513], policy)
        self.assertEqual(client.args['scores'], [{'koid':'one','version':3,'complete':False,'chunks':[]}])
        with self.assertRaisesRegex(ValueError, 'at most 100'):
            memory.assess_claim('claim', [passages[0]]*101, scorer, policy)

if __name__ == '__main__':
    unittest.main()
