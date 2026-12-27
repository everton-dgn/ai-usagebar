# Configuração visual

Abra o painel e entre em **Configurações**. As alterações disponíveis ficam
organizadas nas abas abaixo.

| Aba | Controles |
| --- | --- |
| Geral | Iniciar ao entrar, frequência de atualização e atalho global |
| Provedores | Ordem, visibilidade e acesso à personalização de cada provedor |
| Barra | Itens visíveis, janela de consumo, valores, cores e centralização |
| Preferências | Idioma, aparência, apresentação dos resets e modo do painel |
| Alertas | Ativação das notificações e limiar de consumo |

## Painel e métricas

Alterne entre lista e abas pelo cabeçalho ou pelas preferências. O botão de
fixação mantém a janela aberta quando o foco muda. Arraste suas bordas para
ajustar o tamanho; a ação de redefinir o tamanho restaura a apresentação padrão.

A personalização permite renomear um cartão, escolher métricas favoritas,
ocultar linhas e reorganizar o conteúdo. A apresentação individual do provedor
tem preferências próprias em relação ao painel completo.

Ocultar um cartão ou um item da barra altera a apresentação. Isso não equivale
a sair de uma conta nem revogar suas credenciais.

## Barra de menus

Escolha a janela de consumo global e, quando necessário, uma configuração
específica para cada provedor. As opções do clique direito e da aba **Barra**
controlam a mesma apresentação.

O clique direito no ícone principal traz parte das opções globais: janela,
valor, cor, **Só a conta em uso** e centralização. Janela, valor e cor escolhidos
ali valem para todos os provedores e descartam a escolha individual de cada um,
feita no menu do provedor ou na aba **Barra**. Nessa aba, a opção global vale só
para os provedores sem escolha própria.

**Só a conta em uso** reduz os itens mostrados quando há várias contas de
um provedor. Esse filtro não troca a sessão ativa. A centralização depende de
Acessibilidade. Use a orientação nativa se o aplicativo indicar falta de acesso.
Quando a faixa de provedores não cabe inteira entre os menus e os ícones do
macOS, ela mostra os primeiros, na ordem dos cartões do painel, até onde houver
espaço. Os que ficam de fora continuam no painel e na dica do ícone principal, e
voltam para a faixa quando couberem. Com o painel aberto sob um provedor, a
faixa fica como está enquanto couber. Ela se oculta em tela cheia e quando não
há espaço nem para o primeiro. Também some por um instante quando o ícone
principal muda de lugar, até medir a barra de novo. Quando um aplicativo demora a
responder, a faixa fica no lugar enquanto o macOS confirma espaço livre ao lado
dos ícones. Se um ícone novo surgir nesse momento, ela pode cobri-lo por cerca de
dois segundos. Quando um aplicativo que não tinha ícone cria o primeiro, a faixa
pode sumir ou cobri-lo até localizá-lo: de um a dois segundos no macOS 27, que
informa quantos ícones há na barra, e até cinco nas versões anteriores ou se
outro ícone sair no mesmo instante. Enquanto o macOS não permite medir os menus,
use o ícone principal do AI Usage. A faixa fica no monitor principal e acompanha
o modo de apresentação do aplicativo em primeiro plano.

## Atualização e alertas

O intervalo de coleta pode ser de 1, 5 ou 10 minutos. A ação **Atualizar** pede
uma nova leitura. Em falhas de conexão ou limites do serviço, o painel pode
continuar mostrando a última leitura disponível, identificada como cache.

Os alertas usam leituras novas e o limiar escolhido. A existência de dados em
cache não significa que houve uma nova ultrapassagem do limite.

## Contas e armazenamento

As configurações gráficas não incluem um editor geral de credenciais ou login.
Consulte [contas e provedores](accounts.md) antes de interpretar um cartão ausente
como problema de layout.

O aplicativo preserva a configuração e as preferências existentes. Não é
necessário editar arquivos para usar os controles acima. Os formatos e caminhos
mantidos por compatibilidade estão descritos na [arquitetura](architecture.md).
