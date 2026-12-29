# Testing reorg on localhost

Run each scenario on an independent, disposable local setup. Keep the database from a stopped reader for inspection. Use
the [read-only recovery checks](reorg.md#read-only-checks) to compare saved positions and recovery markers.

## Test Part 1

1. Start the sequencer `make via-multi`, this will start the sequencer and 2 Bitcoin node that we can use to simulate
   reorgs.
2. Start the coordinator and verifier.
3. Make some deposits, make sure to create 1 batch per deposit. So the last created batch should be batch 2.

   ```sh
   # Deposit 1 BTC
   via token deposit \
       --amount 1 \
       --receiver-l2-address 0x36615Cf349d7F6344891B1e7CA7C72883F5dc049 \
       --bridge-address bcrt1p3s7m76wp5seprjy4gdxuxrr8pjgd47q5s8lu9vefxmp0my2p4t9qh6s8kq \
       --l1-rpc-url http://0.0.0.0:18443

   # Deposit 2 BTC
   via token deposit \
       --amount 2 \
       --receiver-l2-address 0x36615Cf349d7F6344891B1e7CA7C72883F5dc049 \
       --bridge-address bcrt1p3s7m76wp5seprjy4gdxuxrr8pjgd47q5s8lu9vefxmp0my2p4t9qh6s8kq \
       --l1-rpc-url http://0.0.0.0:18443
   ```

4. Disconnect the 2 nodes

   ```sh
   # Disconnect the node2 from node1
   docker exec -it via-core-bitcoin-cli2-1 bash -c \
   "IP_BITCOIND=\$(getent hosts bitcoind | awk '{print \$1}') && bitcoin-cli \$RPC_ARGS setban \$IP_BITCOIND add"

   # Disconnect the node1 from node2
   docker exec -it via-core-bitcoin-cli-1 bash -c \
   "IP_BITCOIND2=\$(getent hosts bitcoind2 | awk '{print \$1}') && bitcoin-cli \$RPC_ARGS setban \$IP_BITCOIND2 add"
   ```

5. Make some deposits in the second node, you should not see any transaction or new batch created because this node is
   isolated from the main one running in the port `http://0.0.0.0:18443`

   ```sh
   # Deposit 1 BTC
   via token deposit \
       --amount 3 \
       --receiver-l2-address 0x36615Cf349d7F6344891B1e7CA7C72883F5dc049 \
       --bridge-address bcrt1p3s7m76wp5seprjy4gdxuxrr8pjgd47q5s8lu9vefxmp0my2p4t9qh6s8kq \
       --sender-private-key cRaUbRSn8P8cXUcg6cMZ7oTZ1wbDjktYTsbdGw62tuqqD9ttQWMm \
       --l1-rpc-url http://0.0.0.0:19443

   # Deposit 2 BTC
   via token deposit \
       --amount 4 \
       --receiver-l2-address 0x36615Cf349d7F6344891B1e7CA7C72883F5dc049 \
       --bridge-address bcrt1p3s7m76wp5seprjy4gdxuxrr8pjgd47q5s8lu9vefxmp0my2p4t9qh6s8kq \
       --sender-private-key cRaUbRSn8P8cXUcg6cMZ7oTZ1wbDjktYTsbdGw62tuqqD9ttQWMm \
       --l1-rpc-url http://0.0.0.0:19443
   ```

6. Make a deposit and a withdrawal in the first node, to create a block conflict which requires a reorg

   ```sh
   # Delete the depositor inscriber context
   rm core/lib/via_btc_client/depositor_inscriber_context.json

   # Deposit 5 BTC
   via token deposit \
       --amount 5 \
       --receiver-l2-address 0x36615Cf349d7F6344891B1e7CA7C72883F5dc049 \
       --bridge-address bcrt1p3s7m76wp5seprjy4gdxuxrr8pjgd47q5s8lu9vefxmp0my2p4t9qh6s8kq \
       --sender-private-key cQ4UHjdsGWFMcQ8zXcaSr7m4Kxq9x7g9EKqguTaFH7fA34mZAnqW \
       --l1-rpc-url http://0.0.0.0:18443

   # Create a withdrawal
   via token withdraw --amount 1 --receiver-l1-address bcrt1qx2lk0unukm80qmepjp49hwf9z6xnz0s73k9j56
   ```

7. Create dummy blocks on both nodes

   ```sh
   # Create dummy blocks in node 1
   docker exec -it via-core-bitcoin-cli-1 bash -c \
   "ADDR=\$(bitcoin-cli \$RPC_ARGS -rpcwallet=Alice getnewaddress) && bitcoin-cli \$RPC_ARGS generatetoaddress 2 \$ADDR"

   # Create dummy blocks in node 2
   docker exec -it via-core-bitcoin-cli2-1 bash -c \
   "ADDR=\$(bitcoin-cli \$RPC_ARGS -rpcwallet=Bob getnewaddress) && bitcoin-cli \$RPC_ARGS generatetoaddress 20 \$ADDR"
   ```

8. Stop the sequencer and update the ENVs then restart the sequencer

   ```sh
   # Delay proof publication until the competing branches reconnect.
   VIA_BTC_SENDER_BLOCK_TIME_TO_PROOF=300
   ```

9. Reconnect both nodes

   ```sh
   # Reconnect the node1 from node2
   docker exec -it via-core-bitcoin-cli-1 bash -c \
   "IP_BITCOIND2=\$(getent hosts bitcoind2 | awk '{print \$1}') && bitcoin-cli \$RPC_ARGS setban \$IP_BITCOIND2 remove"

   # Reconnect the node2 from node1
   docker exec -it via-core-bitcoin-cli2-1 bash -c \
   "IP_BITCOIND=\$(getent hosts bitcoind | awk '{print \$1}') && bitcoin-cli \$RPC_ARGS setban \$IP_BITCOIND remove"
   ```

10. Compare each saved block hash with the winning chain. If the reader consumed the replaced deposit or withdrawal,
    expect a recovery marker and no further advance. Check that the affected batch, payments and holds are still
    present.
11. Restart the affected reader against the same database. Verify that the marker still blocks new work. Leave the
    marker and the saved evidence intact. Rolling back to a batch number alone cannot establish the Bitcoin fork point.

## Test Part 2

1. Disconnect the 2 nodes

   ```sh
   # Disconnect the node2 from node1
   docker exec -it via-core-bitcoin-cli2-1 bash -c \
   "IP_BITCOIND=\$(getent hosts bitcoind | awk '{print \$1}') && bitcoin-cli \$RPC_ARGS setban \$IP_BITCOIND add"

   # Disconnect the node1 from node2
   docker exec -it via-core-bitcoin-cli-1 bash -c \
   "IP_BITCOIND2=\$(getent hosts bitcoind2 | awk '{print \$1}') && bitcoin-cli \$RPC_ARGS setban \$IP_BITCOIND2 add"
   ```

2. Connect the verifier with the node 2 and keep the sequencer and coordinator connected with node 1.

   ```sh
   # Set the verifier node url
   VIA_BTC_CLIENT_RPC_URL=http://0.0.0.0:19443

   # Set the sequencer commit block time
   VIA_BTC_SENDER_BLOCK_TIME_TO_PROOF=500
   ```

3. Deposit on the node 1, wait between each deposit to create 2 batches.

   ```sh
   # Deposit 1 BTC
   via token deposit \
       --amount 1 \
       --receiver-l2-address 0x36615Cf349d7F6344891B1e7CA7C72883F5dc049 \
       --bridge-address bcrt1p3s7m76wp5seprjy4gdxuxrr8pjgd47q5s8lu9vefxmp0my2p4t9qh6s8kq \
       --l1-rpc-url http://0.0.0.0:18443

   # Deposit 2 BTC
   via token deposit \
       --amount 2 \
       --receiver-l2-address 0x36615Cf349d7F6344891B1e7CA7C72883F5dc049 \
       --bridge-address bcrt1p3s7m76wp5seprjy4gdxuxrr8pjgd47q5s8lu9vefxmp0my2p4t9qh6s8kq \
       --l1-rpc-url http://0.0.0.0:18443
   ```

4. Make a deposit and a withdrawal in the second node, to create a block conflict which requires a reorg

   ```sh
   # Delete the depositor inscriber context
   rm core/lib/via_btc_client/depositor_inscriber_context.json

   # Deposit 3 BTC
   via token deposit \
       --amount 3 \
       --receiver-l2-address 0x36615Cf349d7F6344891B1e7CA7C72883F5dc049 \
       --bridge-address bcrt1p3s7m76wp5seprjy4gdxuxrr8pjgd47q5s8lu9vefxmp0my2p4t9qh6s8kq \
       --sender-private-key cQ4UHjdsGWFMcQ8zXcaSr7m4Kxq9x7g9EKqguTaFH7fA34mZAnqW \
       --l1-rpc-url http://0.0.0.0:19443

   # Create a withdrawal
   via token withdraw --amount 1 --receiver-l1-address bcrt1qx2lk0unukm80qmepjp49hwf9z6xnz0s73k9j56
   ```

5. Create dummy blocks on both nodes

   ```sh
   # Create dummy blocks in node 1
   docker exec -it via-core-bitcoin-cli-1 bash -c \
   "ADDR=\$(bitcoin-cli \$RPC_ARGS -rpcwallet=Alice getnewaddress) && bitcoin-cli \$RPC_ARGS generatetoaddress 20 \$ADDR"

   # Create dummy blocks in node 2
   docker exec -it via-core-bitcoin-cli2-1 bash -c \
   "ADDR=\$(bitcoin-cli \$RPC_ARGS -rpcwallet=Bob getnewaddress) && bitcoin-cli \$RPC_ARGS generatetoaddress 2 \$ADDR"
   ```

6. Reconnect both nodes

   ```sh
   # Reconnect the node1 from node2
   docker exec -it via-core-bitcoin-cli-1 bash -c \
   "IP_BITCOIND2=\$(getent hosts bitcoind2 | awk '{print \$1}') && bitcoin-cli \$RPC_ARGS setban \$IP_BITCOIND2 remove"

   # Reconnect the node2 from node1
   docker exec -it via-core-bitcoin-cli2-1 bash -c \
   "IP_BITCOIND=\$(getent hosts bitcoind | awk '{print \$1}') && bitcoin-cli \$RPC_ARGS setban \$IP_BITCOIND remove"
   ```

7. Check the verifier against the branch that won. If a saved proof, vote or withdrawal observation lost its supporting
   block, verify that the marker persists and the verifier refuses new withdrawal work. If only unread headers changed,
   check that the verifier resumes after checking the saved chain and excluding affected batches.
8. Check the sequencer and coordinator separately. A reader whose saved work remains on the winning branch should retain
   its checkpoint and continue on that branch.
