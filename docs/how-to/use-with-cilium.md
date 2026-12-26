# Use Cilium with proreus

When Cilium replaces kube-proxy, its agents need an address of the API server that works without a Service. Proreus provides one that is the same on every node: `127.0.0.1:6543`.

The certificates of the API servers must contain `127.0.0.1`. kubeadm does not add it by default.

## New cluster

1. Add the address to the kubeadm configuration, and create the cluster without kube-proxy:

   ```yaml
   apiVersion: kubeadm.k8s.io/v1beta4
   kind: ClusterConfiguration
   apiServer:
     certSANs: ["127.0.0.1"]
   ```

   ```bash
   kubeadm init --config kubeadm.yaml --skip-phases addon/kube-proxy
   ```

2. [Install proreus](install.md). The node is not `Ready` yet, which is fine.
3. Install Cilium with these values, in addition to your own:

   ```yaml
   kubeProxyReplacement: true
   k8sServiceHost: 127.0.0.1
   k8sServicePort: 6543
   ```

4. Add the other nodes: `kubeadm join`, then `proreus install`. A node becomes `Ready` once it has proreus.

## Existing cluster

1. [Install proreus](install.md) on all nodes.
2. Add `127.0.0.1` to `apiServer.certSANs` in the kubeadm configuration of the cluster. Keep the names that are already there:

   ```bash
   kubectl --namespace kube-system edit configmap kubeadm-config
   ```

3. On each control plane node, one after the other, issue the certificate again:

   ```bash
   export KUBECONFIG=/etc/kubernetes/admin.conf
   kubectl --namespace kube-system get configmap kubeadm-config \
     --output jsonpath='{.data.ClusterConfiguration}' > kubeadm.yaml
   mkdir -p /root/old-certificate
   mv /etc/kubernetes/pki/apiserver.crt /etc/kubernetes/pki/apiserver.key /root/old-certificate/
   kubeadm init phase certs apiserver --config kubeadm.yaml
   crictl stop $(crictl ps --quiet --name kube-apiserver)
   ```

   kubelet starts the API server again with the new certificate. Before you continue with the next node, check that it answers and that the certificate contains `127.0.0.1`:

   ```bash
   kubectl get --raw /readyz
   openssl x509 -in /etc/kubernetes/pki/apiserver.crt -noout -ext subjectAltName
   ```

4. Change the address in Cilium:

   ```bash
   helm upgrade cilium cilium --repo https://helm.cilium.io --version YOUR_VERSION \
     --namespace kube-system --reuse-values \
     --set k8sServiceHost=127.0.0.1 --set k8sServicePort=6543
   ```

## Before you uninstall proreus

Change `k8sServiceHost` and `k8sServicePort` back to another address first. `proreus uninstall` and `proreus restore` refuse to run while Cilium is connected through it.
