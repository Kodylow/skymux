set -e
cd "$(dirname "$0")"
echo "127.0.0.1 sky.example" | sudo tee -a /etc/hosts; echo "11.22.33.44 hostile.example shop.example" | sudo tee -a /etc/hosts; sudo ip addr add 11.22.33.44/32 dev lo
openssl req -x509 -newkey rsa:2048 -nodes -keyout ca.key -out ca.crt -days 9 -subj "/CN=ca"
openssl req -newkey rsa:2048 -nodes -keyout s.key -out s.csr -subj "/CN=hostile.example"
printf "subjectAltName=DNS:hostile.example,DNS:shop.example,DNS:sky.example" > ext; openssl x509 -req -in s.csr -CA ca.crt -CAkey ca.key -CAcreateserial -out s.crt -days 9 -extfile ext
sudo "$(which node)" site.js & 
SKYMUX_AUTH_TOKEN=9f4c2a8b7e1d6f0a3c5e8b2d4a7f9c1e7b0d5a3f ../../target/debug/skymux relay --listen 127.0.0.1:9191 --allow-edge-tls --edge-ca-cert ca.crt --express-pages --visitor-pages-per-day 1000 &
echo "daemon off; pid $PWD/n.pid; error_log $PWD/n.err; events {} http { log_format v '\$status \$request_uri site=\$http_sec_fetch_site dest=\$http_sec_fetch_dest cookie=\$http_cookie'; access_log $PWD/access.log v; server { listen 9443 ssl; http2 on; ssl_certificate $PWD/s.crt; ssl_certificate_key $PWD/s.key; location / { proxy_pass http://127.0.0.1:9191; proxy_http_version 1.1; proxy_set_header Host \$http_host; } } }" > n.conf
nginx -v; sudo nginx -c $PWD/n.conf || { sed -i 's/ssl; http2 on;/ssl http2;/' n.conf; sudo nginx -c $PWD/n.conf & } &
sleep 3
npm init -y >/dev/null; npm i playwright@1 >/dev/null; npx playwright install --with-deps chromium firefox webkit > pw.log 2>&1 || tail -20 pw.log
node run.js || { cat access.log; exit 1; }
# again
