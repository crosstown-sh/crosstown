// Each copy button copies the command in its own box, or selects it if the browser refuses.
for(const button of document.querySelectorAll('.copy')) {
  button.onclick=async()=>{
    const code=button.closest('.sample,.command').querySelector('code');
    try {
      await navigator.clipboard.writeText(code.textContent);
      button.textContent='Copied';
    }catch{
      const selection=getSelection(),range=document.createRange();
      range.selectNodeContents(code);selection.removeAllRanges();selection.addRange(range);
      button.textContent='Selected';
    }
    setTimeout(()=>button.textContent='Copy',2000);
  };
}
