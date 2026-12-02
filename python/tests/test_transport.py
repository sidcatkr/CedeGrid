"""Real loopback mTLS and deadline tests; no mock successful network transport."""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import os
import ssl
import subprocess
import tempfile
import threading
import time
import unittest
from unittest.mock import patch
from cedegrid import Client, RemoteError, DeadlineExceeded, ValidationError, command_task, parse_json, stringify_json, MAX_JOB_TASKS, MAX_REQUEST_BYTES


def repository_file(test, relative):
    """A file from the repository checkout. Run from an installed package, the tests find it
    through CEDEGRID_REPOSITORY, and skip without it."""
    root = Path(os.environ.get("CEDEGRID_REPOSITORY") or Path(__file__).resolve().parents[2])
    path = root / relative
    if not path.is_file():
        test.skipTest(f"needs {relative} from the repository; set CEDEGRID_REPOSITORY")
    return path

class ReplyBoundTests(unittest.TestCase):
    def test_the_watchdog_cuts_a_read_that_never_ends(self):
        # A socket timeout bounds one read; a peer that keeps a reply going is cut at the deadline.
        import socket
        from cedegrid.transport import Watchdog
        near,far=socket.socketpair()
        try:
            near.settimeout(10)
            started=time.monotonic()
            with Watchdog(near,started+0.2) as watchdog:
                data=near.recv(1)
            self.assertEqual(data,b'')
            self.assertTrue(watchdog.expired.is_set())
            self.assertLess(time.monotonic()-started,5)
            # A reply that ends in time is never cut.
            other,peer=socket.socketpair()
            try:
                with Watchdog(other,time.monotonic()+30) as quiet:
                    peer.sendall(b'x');self.assertEqual(other.recv(1),b'x')
                self.assertFalse(quiet.expired.is_set())
            finally:other.close();peer.close()
        finally:near.close();far.close()
    @unittest.skipUnless(hasattr(os,'getuid'),'needs POSIX ownership')
    def test_an_existing_download_is_accepted_only_as_the_callers_own_regular_file(self):
        import hashlib
        from cedegrid.client import _same_content
        with tempfile.TemporaryDirectory() as directory:
            root=Path(directory);content=b'artifact';digest=hashlib.sha256(content).hexdigest()
            own=root/'own';own.write_bytes(content);os.chmod(own,0o600)
            self.assertTrue(_same_content(own,digest))
            self.assertFalse(_same_content(own,'0'*64))
            link=root/'link';link.symlink_to(own)
            self.assertFalse(_same_content(link,digest))
            # A file others may write could change after the check.
            shared=root/'shared';shared.write_bytes(content);os.chmod(shared,0o666)
            self.assertFalse(_same_content(shared,digest))
            self.assertFalse(_same_content(root/'absent',digest))
            self.assertFalse(_same_content(root,digest))
    def test_upload_replies_are_checked_for_their_types(self):
        from cedegrid.client import _upload_reply
        self.assertEqual(_upload_reply({'upload_id':'a','offset':3}),('a',3))
        for reply in ({},{'upload_id':1,'offset':3},{'upload_id':'a','offset':'3'},{'upload_id':'a'}):
            with self.subTest(reply=reply),self.assertRaises(RemoteError):_upload_reply(reply)

class TransportTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.temporary=tempfile.TemporaryDirectory()
        cls.root=Path(cls.temporary.name)
        def run(*args):subprocess.run(['openssl',*args],cwd=cls.root,check=True,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
        # A config of its own, so no default extension section joins these: OpenSSL 1.1.1's req
        # adds its v3_ca section beside -addext, and OpenSSL 3 then refuses the duplicated CA.
        (cls.root/'ca.cnf').write_text('[req]\ndistinguished_name=dn\nx509_extensions=ca\n[dn]\n[ca]\nbasicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign\nsubjectKeyIdentifier=hash\n')
        for ca in ('ca','wrong'):
            run('req','-x509','-newkey','rsa:2048','-nodes','-keyout',ca+'.key','-out',ca+'.pem','-subj','/CN='+ca,'-days','1','-config','ca.cnf')
        for name in ('server','operator','unauthorized'):
            run('req','-newkey','rsa:2048','-nodes','-keyout',name+'.key','-out',name+'.csr','-subj','/CN='+name,'-config','ca.cnf')
            # Python 3.13 and later verify strictly by default, which asks every certificate below the
            # root for its authority key identifier.
            identifiers='subjectKeyIdentifier=hash\nauthorityKeyIdentifier=keyid\n'
            (cls.root/(name+'.ext')).write_text(('basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature,keyEncipherment\nsubjectAltName=IP:127.0.0.1\nextendedKeyUsage=serverAuth\n' if name=='server' else 'basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=clientAuth\n')+identifiers)
            run('x509','-req','-in',name+'.csr','-CA','ca.pem','-CAkey','ca.key','-CAcreateserial','-out',name+'.pem','-days','1','-extfile',name+'.ext')
        cls.requests=0
        class Handler(BaseHTTPRequestHandler):
            def log_message(self,*args):pass
            def do_POST(self):
                cls.requests+=1
                subject=dict(item for section in self.connection.getpeercert()['subject'] for item in section)
                if subject.get('commonName')!='operator':self.send_response(403);self.end_headers();self.wfile.write(b'{}');return
                request=parse_json(self.rfile.read(int(self.headers['Content-Length'])))
                if request['op']=='redirect':self.send_response(302);self.send_header('Location','/v1/rpc');self.end_headers();return
                self.send_response(200);self.end_headers()
                try:
                    if request['op']=='slow':self.wfile.write(b'{"kind":"');self.wfile.flush();time.sleep(.25);self.wfile.write(b'ok"}');return
                    if request['op']=='large':self.wfile.write(b'x'*(3*1024*1024+1));return
                    self.wfile.write(stringify_json({'kind':'echo','body':request}).encode())
                except (BrokenPipeError,ConnectionResetError,ssl.SSLError):pass
        cls.server=ThreadingHTTPServer(('127.0.0.1',0),Handler)
        context=ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.load_cert_chain(cls.root/'server.pem',cls.root/'server.key')
        context.load_verify_locations(cls.root/'ca.pem');context.verify_mode=ssl.CERT_REQUIRED
        cls.server.socket=context.wrap_socket(cls.server.socket,server_side=True)
        cls.thread=threading.Thread(target=cls.server.serve_forever,daemon=True);cls.thread.start()
        cls.endpoint='https://127.0.0.1:'+str(cls.server.server_port)
    @classmethod
    def tearDownClass(cls):cls.server.shutdown();cls.server.server_close();cls.thread.join();cls.temporary.cleanup()
    def client(self,name='operator',**options):
        options={'ca':self.root/'ca.pem','certificate':self.root/(name+'.pem'),'private_key':self.root/(name+'.key'),'max_transfer_bytes_per_second':0,**options}
        return Client(self.endpoint,**options)
    def test_exact_numeric_transport_and_environment_proxy_bypass(self):
        with patch.dict(os.environ,{'HTTPS_PROXY':'http://127.0.0.1:1','HTTP_PROXY':'http://127.0.0.1:1','ALL_PROXY':'http://127.0.0.1:1'}):
            result=self.client().request('echo',generation=2**53+1,metadata={'integer':2**64-1,'float':1.0,'zero':-0.0})['body']
        self.assertEqual(result['generation'],2**53+1);self.assertEqual(result['metadata']['integer'],2**64-1)
        self.assertIs(type(result['metadata']['float']),float)
        self.assertIn('-0.0',stringify_json(result))
    def test_job_specs_carry_contention_only_when_set(self):
        plain=command_task('plain',['worker'],'/home/user')
        modes={'cpu':'yield_first','gpu_memory':'neutral'}
        override=command_task('override',['worker'],'/home/user',contention_modes=modes)
        body=self.client().request('submit',job={'job_id':'job','pool_id':'pool','priority':0,'tasks':[plain,override]})['body']
        sent=body['job']['tasks']
        self.assertNotIn('contention',sent[0])
        self.assertEqual(sent[1]['contention'],{'modes':modes})
        fixture=parse_json(repository_file(self,'tests/contracts/cedegrid-0.2.json').read_bytes())
        for case in fixture['job_contention_cases']:
            if case['accepted']:
                self.assertEqual(command_task('t',['worker'],'/home/user',contention_modes=case['modes'])['contention'],{'modes':case['modes']},case['id'])
                continue
            with self.assertRaises(ValidationError,msg=case['id']):
                command_task('t',['worker'],'/home/user',contention_modes=case['modes'])
        with self.assertRaises(ValidationError):
            command_task('t',['worker'],'/home/user',contention_modes=['cpu'])
        for case in fixture['run_option_cases']:
            if 'sdk' not in case:
                continue
            args=dict(case['sdk'])
            if not case['accepted']:
                with self.assertRaises(ValidationError,msg=case['id']):
                    command_task('t',['worker'],'/home/user',**args)
                continue
            sent=command_task('t',['worker'],'/home/user',**args)
            if case['wire'] is None:
                self.assertNotIn('contention',sent,case['id']);continue
            wire=dict(case['wire'])
            for name in ('admit_immediately','unprotected'):
                if name in wire:
                    grant=sent['contention'].pop(name);wire.pop(name)
                    self.assertEqual(set(grant),{'confirmed','requested_unix_ms'},case['id'])
                    self.assertTrue(grant['confirmed'],case['id'])
            self.assertEqual(sent['contention'],wire,case['id'])
    def test_submit_batch_sends_one_job_and_refuses_before_sending(self):
        client=self.client()
        tasks=[command_task(f'batch-{i}',['worker',str(i)],'/home/user') for i in range(3)]
        before=self.requests
        body=client.submit_batch('job','pool',tasks,priority=5)['body']
        self.assertEqual(self.requests,before+1)
        self.assertEqual(body,{'op':'submit','job':{'job_id':'job','pool_id':'pool','priority':5,'tasks':tasks}})
        # About 1.3 KiB a task, so 3000 of them pass 3 MiB.
        large=[command_task(f'large-{i}',['worker','x'*1024],'/home/user') for i in range(3000)]
        refused={
            'empty':(('job','pool',[]),{}),
            'not a list':(('job','pool',tasks[0]),{}),
            'too many':(('job','pool',[tasks[0]]*(MAX_JOB_TASKS+1)),{}),
            'no task ID':(('job','pool',[tasks[0],{'argv':['worker']}]),{}),
            'duplicate':(('job','pool',(tasks[0],tasks[1],tasks[0])),{}),
            'empty job ID':(('','pool',tasks),{}),
            'empty pool ID':(('job','',tasks),{}),
            'priority':(('job','pool',tasks),{'priority':2**31}),
            'too large':(('job','pool',large),{}),
        }
        before=self.requests
        for name,(args,options) in refused.items():
            with self.assertRaises(ValidationError,msg=name) as caught:client.submit_batch(*args,**options)
            self.assertEqual(caught.exception.code,'ERR_CEDEGRID_VALIDATION',name)
        self.assertEqual(self.requests,before)
        with self.assertRaises(ValidationError) as caught:client.submit_batch('job','pool',large)
        self.assertIn('over the 3 MiB RPC limit',str(caught.exception))
        with self.assertRaises(ValidationError) as caught:client.submit_batch('job','pool',[tasks[1],tasks[1]])
        self.assertEqual(str(caught.exception),'task ID batch-1 appears more than once in the batch')
    def test_batch_bounds_match_the_coordinator(self):
        source=repository_file(self,'src/coordinator.rs').read_text()
        self.assertEqual(MAX_JOB_TASKS,100_000)
        self.assertIn('job.tasks.len() <= 100_000',source)
        self.assertEqual(MAX_REQUEST_BYTES,3*1024*1024)
        self.assertIn('DefaultBodyLimit::max(3 * 1024 * 1024)',source)
    def test_wrong_ca_wrong_hostname_and_unauthorized_leaf(self):
        with self.assertRaises(RemoteError):self.client(ca=self.root/'wrong.pem').request('echo')
        original=self.endpoint;self.endpoint=original.replace('127.0.0.1','localhost')
        try:
            with self.assertRaises(RemoteError) as caught:self.client().request('echo')
            self.assertIsInstance(caught.exception.cause,ssl.SSLCertVerificationError)
        finally:self.endpoint=original
        with self.assertRaises(RemoteError) as caught:self.client('unauthorized').request('echo')
        self.assertEqual(caught.exception.code,'ERR_CEDEGRID_HTTP')
        missing=self.client();missing.context=ssl.create_default_context(cafile=str(self.root/'ca.pem'))
        with self.assertRaises(RemoteError):missing.request('echo')
    def test_redirect_is_not_followed_and_responses_are_bounded(self):
        before=self.requests
        with self.assertRaises(RemoteError):self.client().request('redirect')
        self.assertEqual(self.requests,before+1)
        with self.assertRaises(RemoteError) as caught:self.client().request('large')
        self.assertEqual(caught.exception.code,'ERR_CEDEGRID_RESPONSE_TOO_LARGE')
    def test_end_to_end_body_pacing_and_queue_deadlines(self):
        slow=self.client(timeout=.05);start=time.monotonic()
        with self.assertRaises(DeadlineExceeded):slow.request('slow')
        self.assertLess(time.monotonic()-start,.2)
        paced=self.client(timeout=.02,max_transfer_bytes_per_second=1)
        before=self.requests
        with self.assertRaises(DeadlineExceeded):paced.request('echo')
        self.assertEqual(self.requests,before)
        queued=self.client(timeout=.02);queued._request_lock.acquire()
        try:
            with self.assertRaises(DeadlineExceeded):queued.request('echo')
        finally:queued._request_lock.release()
    def test_dns_cannot_transmit_after_deadline(self):
        # The lookup blocks until released, so the check does not depend on the runner's speed.
        from cedegrid import transport
        lookup=transport.socket.getaddrinfo
        release=threading.Event();finished=threading.Event()
        def slow_lookup(*args,**kwargs):
            try:release.wait(5);return lookup(*args,**kwargs)
            finally:finished.set()
        client=self.client(timeout=.02);before=self.requests
        with patch.object(transport.socket,'getaddrinfo',side_effect=slow_lookup):
            with self.assertRaises(DeadlineExceeded):client.request('echo')
            self.assertFalse(finished.is_set())
            release.set();self.assertTrue(finished.wait(5))
        time.sleep(.12);self.assertEqual(self.requests,before)

if __name__=='__main__':unittest.main()
