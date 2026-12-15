#![no_std]

use predicate_client::Attestation;
use soroban_sdk::xdr::ToXdr;
use soroban_sdk::{
    contract, contracterror, contractimpl, symbol_short, Address, Bytes, Env, String, Symbol,
};

// Storage keys
const ADMIN: Symbol = symbol_short!("admin");
const REGISTRY: Symbol = symbol_short!("registry");
const POLICY: Symbol = symbol_short!("policy");

/// Storage key for token balances: (BALANCE, address) -> i128
const BALANCE: Symbol = symbol_short!("balance");

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum TokenError {
    InsufficientBalance = 1,
    InvalidAmount = 2,
}

/// A minimal token contract that requires Predicate attestation for transfers.
///
/// This demonstrates how to integrate `predicate-client` into a Soroban contract.
/// Every transfer must be accompanied by a valid attestation from a registered attester,
/// proving the transaction satisfies the configured compliance policy.
#[contract]
pub struct CompliantTokenContract;

#[contractimpl]
impl CompliantTokenContract {
    /// Deploy the token with a Predicate Registry binding.
    ///
    /// # Arguments
    /// * `admin` - Token admin who can mint
    /// * `registry` - Address of the deployed PredicateRegistry contract
    /// * `policy_id` - Policy identifier (e.g. "x-a1b2c3d4e5f6g7h8")
    ///
    /// The network is not configured here: the registry derives it from the ledger
    /// when it builds the attestation digest.
    pub fn __constructor(e: &Env, admin: Address, registry: Address, policy_id: String) {
        e.storage().instance().set(&ADMIN, &admin);
        e.storage().instance().set(&REGISTRY, &registry);
        e.storage().instance().set(&POLICY, &policy_id);

        // Register with the Predicate Registry as part of deployment, so the
        // token is usable after a single transaction.  Storing `registry` and
        // `policy_id` above only records them here; the registry keeps its own
        // mapping, and that is what `transfer` validates against.
        //
        // Deliberately no `admin.require_auth()`: the deployer is already
        // authorizing this deployment and choosing the admin, and demanding the
        // admin's signature too would break deploys where the admin is not the
        // deployer.  Registering a brand-new contract's own policy affects
        // nothing but that contract.
        Self::write_policy_to_registry(e, &registry, &policy_id);
    }

    /// Register this contract's policy with the Predicate Registry.
    ///
    /// The constructor already does this, so a freshly deployed token needs no
    /// follow-up call.  Kept so the entry can be re-registered if the registry's
    /// mapping is ever cleared.  The admin must authorize.
    pub fn register_policy(e: &Env) {
        let admin: Address = e.storage().instance().get(&ADMIN).unwrap();
        admin.require_auth();

        let registry: Address = e.storage().instance().get(&REGISTRY).unwrap();
        let policy_id: String = e.storage().instance().get(&POLICY).unwrap();
        Self::write_policy_to_registry(e, &registry, &policy_id);
    }

    /// Write this contract's policy id into the registry.
    ///
    /// The registry's `set_policy_id` keys the policy by its caller, so the
    /// call has to come from the token itself — an admin acting directly on the
    /// registry cannot register on the token's behalf.  The token's own
    /// authorization is implicit as the invoking contract.
    fn write_policy_to_registry(e: &Env, registry: &Address, policy_id: &String) {
        let args: soroban_sdk::Vec<soroban_sdk::Val> = soroban_sdk::vec![
            e,
            soroban_sdk::IntoVal::into_val(&e.current_contract_address(), e),
            soroban_sdk::IntoVal::into_val(policy_id, e),
        ];
        e.invoke_contract::<()>(registry, &Symbol::new(e, "set_policy_id"), args);
    }

    /// Mint tokens to an address. Admin only, no attestation required.
    pub fn mint(e: &Env, to: Address, amount: i128) {
        let admin: Address = e.storage().instance().get(&ADMIN).unwrap();
        admin.require_auth();

        let key = (BALANCE, to.clone());
        let current: i128 = e.storage().persistent().get(&key).unwrap_or(0);
        e.storage().persistent().set(&key, &(current + amount));
    }

    /// Transfer tokens. Requires a valid Predicate attestation.
    ///
    /// This is the key function: before moving tokens, it calls the Predicate
    /// Registry via `predicate_client::authorize_transaction()` to verify that
    /// the transfer is compliant with the configured policy.
    pub fn transfer(
        e: &Env,
        from: Address,
        to: Address,
        amount: i128,
        attestation: Attestation,
    ) -> Result<(), TokenError> {
        from.require_auth();

        if amount <= 0 {
            return Err(TokenError::InvalidAmount);
        }

        // Check balance
        let from_key = (BALANCE, from.clone());
        let balance: i128 = e.storage().persistent().get(&from_key).unwrap_or(0);
        if balance < amount {
            return Err(TokenError::InsufficientBalance);
        }

        // --- Predicate compliance check ---
        let registry: Address = e.storage().instance().get(&REGISTRY).unwrap();
        let policy: String = e.storage().instance().get(&POLICY).unwrap();

        // Encode the *concrete* transfer call (selector + all arguments) so the
        // attestation binds the recipient and amount — not just the function
        // selector. Without `to` in the signed digest, an attestation approved
        // for one recipient could be redirected to any other recipient.
        let encoded_call = encode_transfer_call(e, &from, &to, amount);

        // On failure the registry returns an `Err`, which `invoke_contract`
        // propagates as a trap carrying the registry's exact error code
        // (e.g. `Error(Contract, #4)` for an expired attestation). We deliberately
        // do not catch and remap it: propagating the real error preserves far more
        // detail than a generic "not authorized" code, and Soroban `#[contracterror]`
        // enums are `#[repr(u32)]` and cannot carry the underlying error as a payload.
        predicate_client::authorize_transaction(
            e,
            &registry,
            &attestation,
            &encoded_call,
            &from,
            amount,
            &e.current_contract_address(),
            &policy,
        );
        // --- End compliance check ---

        // Execute transfer. Read the recipient balance only after debiting the
        // sender, so a transfer to oneself leaves the balance unchanged.
        e.storage().persistent().set(&from_key, &(balance - amount));
        let to_key = (BALANCE, to.clone());
        let to_balance: i128 = e.storage().persistent().get(&to_key).unwrap_or(0);
        e.storage()
            .persistent()
            .set(&to_key, &(to_balance + amount));

        Ok(())
    }

    /// Query token balance.
    pub fn balance(e: &Env, account: Address) -> i128 {
        let key = (BALANCE, account);
        e.storage().persistent().get(&key).unwrap_or(0)
    }

    /// Query the registry address.
    pub fn registry(e: &Env) -> Address {
        e.storage().instance().get(&REGISTRY).unwrap()
    }

    /// Query the policy ID.
    pub fn policy_id(e: &Env) -> String {
        e.storage().instance().get(&POLICY).unwrap()
    }
}

/// Deterministically encode a concrete `transfer` call (selector + arguments)
/// for inclusion in the attestation digest. The attester signs over this, so
/// every argument that matters for compliance — including the recipient — is
/// bound to the attestation and cannot be swapped at submission time.
pub fn encode_transfer_call(e: &Env, from: &Address, to: &Address, amount: i128) -> Bytes {
    let mut call_data = Bytes::from_slice(e, b"transfer(address,address,i128)");
    call_data.append(&from.clone().to_xdr(e));
    call_data.append(&to.clone().to_xdr(e));
    call_data.append(&Bytes::from_slice(e, &amount.to_be_bytes()));
    Bytes::from_slice(e, &e.crypto().sha256(&call_data).to_array())
}

#[cfg(test)]
mod test {
    extern crate std;

    use super::*;
    use predicate_registry::{PredicateRegistryContract, Statement};
    use soroban_sdk::{testutils::Address as _, BytesN, Env};

    fn generate_ed25519_keypair(e: &Env) -> (ed25519_dalek::SigningKey, BytesN<32>) {
        use ed25519_dalek::SigningKey;
        use rand::rngs::OsRng;
        let sk = SigningKey::generate(&mut OsRng);
        let pk_bytes = sk.verifying_key().to_bytes();
        (sk, BytesN::from_array(e, &pk_bytes))
    }

    fn sign_hash(e: &Env, sk: &ed25519_dalek::SigningKey, hash: &BytesN<32>) -> BytesN<64> {
        use ed25519_dalek::Signer;
        let sig = sk.sign(&hash.to_array());
        BytesN::from_array(e, &sig.to_bytes())
    }

    /// Deploy a registry owned by `owner` and return its address.
    fn deploy_registry(e: &Env, owner: &Address) -> Address {
        e.register(PredicateRegistryContract, (owner.clone(),))
    }

    /// The constructor registers the policy, so a freshly deployed token is
    /// usable without a follow-up `register_policy()` call.
    #[test]
    fn test_constructor_registers_policy() {
        let e = Env::default();
        e.mock_all_auths();

        let policy_id = String::from_str(&e, "x-example-policy");

        let registry_owner = Address::generate(&e);
        let registry_addr = deploy_registry(&e, &registry_owner);
        let registry_client =
            predicate_registry::PredicateRegistryContractClient::new(&e, &registry_addr);

        // The registry knows nothing about a contract it has never seen.
        let unknown = Address::generate(&e);
        assert_eq!(
            registry_client.get_policy_id(&unknown),
            String::from_str(&e, "")
        );

        let admin = Address::generate(&e);
        let token_addr = e.register(
            CompliantTokenContract,
            (admin.clone(), registry_addr.clone(), policy_id.clone()),
        );

        // No register_policy() call — deployment alone must be enough.
        assert_eq!(registry_client.get_policy_id(&token_addr), policy_id);
    }

    /// The constructor must not require the admin's signature: the admin is
    /// frequently not the deployer, and demanding its auth would make such a
    /// deploy impossible in one transaction.  No auth is mocked here, so any
    /// `require_auth` on the deploy path would fail this test.
    #[test]
    fn test_constructor_does_not_require_admin_auth() {
        let e = Env::default();

        let policy_id = String::from_str(&e, "x-example-policy");

        let registry_owner = Address::generate(&e);
        let registry_addr = deploy_registry(&e, &registry_owner);
        let registry_client =
            predicate_registry::PredicateRegistryContractClient::new(&e, &registry_addr);

        // An admin that is deliberately *not* the deployer and never signs.
        let third_party_admin = Address::generate(&e);
        let token_addr = e.register(
            CompliantTokenContract,
            (third_party_admin, registry_addr.clone(), policy_id.clone()),
        );

        assert_eq!(registry_client.get_policy_id(&token_addr), policy_id);
    }

    /// `register_policy()` stays available and idempotent for tokens deployed
    /// before the constructor did the work.
    #[test]
    fn test_register_policy_is_idempotent() {
        let e = Env::default();
        e.mock_all_auths();

        let policy_id = String::from_str(&e, "x-example-policy");

        let registry_owner = Address::generate(&e);
        let registry_addr = deploy_registry(&e, &registry_owner);
        let registry_client =
            predicate_registry::PredicateRegistryContractClient::new(&e, &registry_addr);

        let admin = Address::generate(&e);
        let token_addr = e.register(
            CompliantTokenContract,
            (admin.clone(), registry_addr.clone(), policy_id.clone()),
        );
        let token = CompliantTokenContractClient::new(&e, &token_addr);

        assert_eq!(registry_client.get_policy_id(&token_addr), policy_id);
        token.register_policy();
        assert_eq!(registry_client.get_policy_id(&token_addr), policy_id);
    }

    /// Full end-to-end: deploy registry, deploy token, mint, transfer with attestation
    #[test]
    fn test_compliant_transfer() {
        let e = Env::default();
        e.mock_all_auths();

        let policy_id = String::from_str(&e, "x-example-policy");

        // 1. Deploy the Predicate Registry
        let registry_owner = Address::generate(&e);
        let registry_addr = e.register(PredicateRegistryContract, (registry_owner.clone(),));
        let registry_client =
            predicate_registry::PredicateRegistryContractClient::new(&e, &registry_addr);

        // 2. Register an attester
        let (attester_sk, attester_pk) = generate_ed25519_keypair(&e);
        registry_client.register_attester(&registry_owner, &attester_pk);

        // 3. Deploy the compliant token
        let admin = Address::generate(&e);
        let token_addr = e.register(
            CompliantTokenContract,
            (admin.clone(), registry_addr.clone(), policy_id.clone()),
        );
        let token = CompliantTokenContractClient::new(&e, &token_addr);

        // 4. Register policy with the registry
        token.register_policy();

        // 5. Mint tokens
        let alice = Address::generate(&e);
        let bob = Address::generate(&e);
        token.mint(&alice, &1000);
        assert_eq!(token.balance(&alice), 1000);

        // 6. Build attestation for the transfer
        let transfer_amount: i128 = 250;
        let encoded_call = encode_transfer_call(&e, &alice, &bob, transfer_amount);

        let statement = Statement {
            uuid: String::from_str(&e, "transfer-001"),
            msg_sender: alice.clone(),
            target: token_addr.clone(),
            msg_value: transfer_amount,
            encoded_sig_and_args: encoded_call,
            policy: policy_id.clone(),
            expiration: e.ledger().timestamp() + 600,
        };

        // Hash and sign (this is what the Predicate API does off-chain)
        let hash = registry_client.hash_statement(&statement);
        let signature = sign_hash(&e, &attester_sk, &hash);

        let attestation = Attestation {
            uuid: statement.uuid.clone(),
            expiration: statement.expiration,
            attester: attester_pk,
            signature,
        };

        // 7. Transfer with attestation — should succeed
        token.transfer(&alice, &bob, &transfer_amount, &attestation);

        assert_eq!(token.balance(&alice), 750);
        assert_eq!(token.balance(&bob), 250);
    }

    /// A transfer to oneself must leave the balance unchanged. The recipient's
    /// balance has to be read after the sender's is debited, otherwise both
    /// writes hit the same key and the second one credits tokens that were
    /// never debited.
    #[test]
    fn test_self_transfer_does_not_mint() {
        let e = Env::default();
        e.mock_all_auths();

        let policy_id = String::from_str(&e, "x-example-policy");
        let registry_owner = Address::generate(&e);
        let registry_addr = e.register(PredicateRegistryContract, (registry_owner.clone(),));
        let registry_client =
            predicate_registry::PredicateRegistryContractClient::new(&e, &registry_addr);
        let (attester_sk, attester_pk) = generate_ed25519_keypair(&e);
        registry_client.register_attester(&registry_owner, &attester_pk);

        let admin = Address::generate(&e);
        let token_addr = e.register(
            CompliantTokenContract,
            (admin.clone(), registry_addr.clone(), policy_id.clone()),
        );
        let token = CompliantTokenContractClient::new(&e, &token_addr);

        let alice = Address::generate(&e);
        token.mint(&alice, &1000);

        let amount: i128 = 400;
        let statement = Statement {
            uuid: String::from_str(&e, "self-transfer-001"),
            msg_sender: alice.clone(),
            target: token_addr.clone(),
            msg_value: amount,
            encoded_sig_and_args: encode_transfer_call(&e, &alice, &alice, amount),
            policy: policy_id.clone(),
            expiration: e.ledger().timestamp() + 600,
        };
        let hash = registry_client.hash_statement(&statement);
        let attestation = Attestation {
            uuid: statement.uuid.clone(),
            expiration: statement.expiration,
            attester: attester_pk,
            signature: sign_hash(&e, &attester_sk, &hash),
        };

        token.transfer(&alice, &alice, &amount, &attestation);

        assert_eq!(token.balance(&alice), 1000);
    }

    /// An attestation approved for a specific recipient must not be usable to
    /// send tokens to a *different* recipient. This guards the fix that binds
    /// `to` into the signed call data.
    #[test]
    #[should_panic(expected = "Error(Crypto, InvalidInput)")] // signed digest bound `bob`, not `carol`
    fn test_transfer_redirected_recipient_rejected() {
        let e = Env::default();
        e.mock_all_auths();

        let policy_id = String::from_str(&e, "x-example-policy");

        let registry_owner = Address::generate(&e);
        let registry_addr = e.register(PredicateRegistryContract, (registry_owner.clone(),));
        let registry_client =
            predicate_registry::PredicateRegistryContractClient::new(&e, &registry_addr);

        let (attester_sk, attester_pk) = generate_ed25519_keypair(&e);
        registry_client.register_attester(&registry_owner, &attester_pk);

        let admin = Address::generate(&e);
        let token_addr = e.register(
            CompliantTokenContract,
            (admin.clone(), registry_addr.clone(), policy_id.clone()),
        );
        let token = CompliantTokenContractClient::new(&e, &token_addr);
        token.register_policy();

        let alice = Address::generate(&e);
        let bob = Address::generate(&e);
        let carol = Address::generate(&e);
        token.mint(&alice, &1000);

        let transfer_amount: i128 = 250;
        // Attester approves a transfer to BOB.
        let encoded_call = encode_transfer_call(&e, &alice, &bob, transfer_amount);
        let statement = Statement {
            uuid: String::from_str(&e, "transfer-redirect"),
            msg_sender: alice.clone(),
            target: token_addr.clone(),
            msg_value: transfer_amount,
            encoded_sig_and_args: encoded_call,
            policy: policy_id.clone(),
            expiration: e.ledger().timestamp() + 600,
        };
        let hash = registry_client.hash_statement(&statement);
        let signature = sign_hash(&e, &attester_sk, &hash);
        let attestation = Attestation {
            uuid: statement.uuid.clone(),
            expiration: statement.expiration,
            attester: attester_pk,
            signature,
        };

        // Attacker (Alice) tries to redirect the approved attestation to CAROL.
        token.transfer(&alice, &carol, &transfer_amount, &attestation);
    }

    /// The companion to the recipient test, for the amount. `transfer` derives
    /// both `msg_value` and `encoded_sig_and_args` from its live `amount`, so an
    /// attestation approved for one amount cannot be spent at another — the case
    /// an integration would re-open by forwarding a user-supplied amount into the
    /// statement instead of rebuilding it.
    #[test]
    #[should_panic(expected = "Error(Crypto, InvalidInput)")] // signed digest bound 250, not 100
    fn test_transfer_tampered_amount_rejected() {
        let e = Env::default();
        e.mock_all_auths();

        let policy_id = String::from_str(&e, "x-example-policy");

        let registry_owner = Address::generate(&e);
        let registry_addr = e.register(PredicateRegistryContract, (registry_owner.clone(),));
        let registry_client =
            predicate_registry::PredicateRegistryContractClient::new(&e, &registry_addr);

        let (attester_sk, attester_pk) = generate_ed25519_keypair(&e);
        registry_client.register_attester(&registry_owner, &attester_pk);

        let admin = Address::generate(&e);
        let token_addr = e.register(
            CompliantTokenContract,
            (admin.clone(), registry_addr.clone(), policy_id.clone()),
        );
        let token = CompliantTokenContractClient::new(&e, &token_addr);

        let alice = Address::generate(&e);
        let bob = Address::generate(&e);
        token.mint(&alice, &1000);

        // Attester approves a transfer of 250.
        let approved_amount: i128 = 250;
        let statement = Statement {
            uuid: String::from_str(&e, "transfer-amount"),
            msg_sender: alice.clone(),
            target: token_addr.clone(),
            msg_value: approved_amount,
            encoded_sig_and_args: encode_transfer_call(&e, &alice, &bob, approved_amount),
            policy: policy_id.clone(),
            expiration: e.ledger().timestamp() + 600,
        };
        let hash = registry_client.hash_statement(&statement);
        let attestation = Attestation {
            uuid: statement.uuid.clone(),
            expiration: statement.expiration,
            attester: attester_pk,
            signature: sign_hash(&e, &attester_sk, &hash),
        };

        // Alice reuses it for a different amount. 100 is within her balance and
        // passes the token's own checks, so the rejection can only come from the
        // registry failing to verify the rebuilt digest.
        token.transfer(&alice, &bob, &100, &attestation);
    }

    #[test]
    #[should_panic(expected = "HostError: Error(Contract")]
    fn test_transfer_without_valid_attestation() {
        let e = Env::default();
        e.mock_all_auths();

        let policy_id = String::from_str(&e, "x-example-policy");

        // Deploy registry and register a real attester
        let registry_owner = Address::generate(&e);
        let registry_addr = e.register(PredicateRegistryContract, (registry_owner.clone(),));
        let registry_client =
            predicate_registry::PredicateRegistryContractClient::new(&e, &registry_addr);

        let (_attester_sk, attester_pk) = generate_ed25519_keypair(&e);
        registry_client.register_attester(&registry_owner, &attester_pk);

        let admin = Address::generate(&e);
        let token_addr = e.register(
            CompliantTokenContract,
            (admin.clone(), registry_addr.clone(), policy_id.clone()),
        );
        let token = CompliantTokenContractClient::new(&e, &token_addr);

        // Register policy so the only failure is the bad attestation
        token.register_policy();

        let alice = Address::generate(&e);
        let bob = Address::generate(&e);
        token.mint(&alice, &1000);

        // Fake attestation with garbage signature — should fail verification
        let attestation = Attestation {
            uuid: String::from_str(&e, "fake-uuid"),
            expiration: e.ledger().timestamp() + 600,
            attester: BytesN::from_array(&e, &[0xFFu8; 32]),
            signature: BytesN::from_array(&e, &[0x00u8; 64]),
        };

        token.transfer(&alice, &bob, &100, &attestation);
    }
}
