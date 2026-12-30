# Private CA test identity

A certificate authority that no trust store contains, and a server certificate
it signed. The tests use them to stand in for a private gateway or a
TLS-inspecting proxy: a client trusts the server only when `SSL_CERT_FILE`
names `ca.pem`.

`server-key.pem` is a deliberately public, test-only private key. Never use it
for a real service or install `ca.pem` in a system trust store. The CA's own key
was discarded after signing, so nothing else can be issued under it. The server
certificate covers only `fixture.invalid`, `localhost` and `127.0.0.1`.

Generated locally with OpenSSL (no external server or credential):

```sh
openssl ecparam -name prime256v1 -genkey -noout | openssl pkcs8 -topk8 -nocrypt -out ca-key.pem
openssl req -x509 -new -key ca-key.pem -sha256 -days 36500 \
  -subj '/CN=octet test private CA' \
  -addext 'basicConstraints=critical,CA:TRUE' \
  -addext 'keyUsage=critical,keyCertSign,cRLSign' -out ca.pem
openssl ecparam -name prime256v1 -genkey -noout | openssl pkcs8 -topk8 -nocrypt -out server-key.pem
openssl req -new -key server-key.pem -subj '/CN=fixture.invalid' -out server.csr
printf '%s\n' 'basicConstraints=critical,CA:FALSE' 'keyUsage=critical,digitalSignature' \
  'extendedKeyUsage=serverAuth' \
  'subjectAltName=DNS:fixture.invalid,DNS:localhost,IP:127.0.0.1' > ext.cnf
openssl x509 -req -in server.csr -CA ca.pem -CAkey ca-key.pem -CAcreateserial \
  -sha256 -days 36500 -extfile ext.cnf -out server.pem
rm ca-key.pem server.csr ext.cnf ca.srl
```

Generation is not run by tests. `../../support/private_ca.rs` serves the
identity on a loopback port.
