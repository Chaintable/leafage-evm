use super::*;

impl<'a, H: ArbHost> ArbStorage<'a, H> {
    pub(in crate::arbitrum::precompile) fn burn_precompile_balance(
        &mut self,
        precompile: Address,
        value: U256,
    ) -> Result<(), PrecompileError> {
        if value.is_zero() {
            return Ok(());
        }
        self.context
            .transfer_balance(precompile, Address::ZERO, value)
            .map_err(|e| PrecompileError::Fatal(format!("{e:?}")))?
            .map_or(Ok(()), |err| {
                Err(PrecompileError::other(format!("{err:?}")))
            })
    }

    pub(in crate::arbitrum::precompile) fn transfer_balance(
        &mut self,
        from: Address,
        to: Address,
        value: U256,
    ) -> Result<(), PrecompileError> {
        if value.is_zero() || from == to {
            return Ok(());
        }
        self.context
            .transfer_balance(from, to, value)
            .map_err(|e| PrecompileError::Fatal(format!("{e:?}")))?
            .map_or(Ok(()), |err| {
                Err(PrecompileError::other(format!("{err:?}")))
            })
    }

    pub(in crate::arbitrum::precompile) fn mint_balance(
        &mut self,
        account: Address,
        amount: U256,
    ) -> Result<(), PrecompileError> {
        let ok = self
            .context
            .incr_balance(account, amount)
            .map_err(|e| PrecompileError::Fatal(format!("{e:?}")))?;
        if !ok {
            return Err(PrecompileError::other("balance overflow"));
        }
        Ok(())
    }

    pub(in crate::arbitrum::precompile) fn burn_balance(
        &mut self,
        account: Address,
        amount: U256,
    ) -> Result<(), PrecompileError> {
        let ok = self
            .context
            .decr_balance(account, amount)
            .map_err(|e| PrecompileError::Fatal(format!("{e:?}")))?;
        if !ok {
            return Err(PrecompileError::other("burn amount exceeds balance"));
        }
        Ok(())
    }
}
